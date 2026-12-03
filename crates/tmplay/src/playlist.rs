//! The files a command line names, in the order they play.
//!
//! A file is a queue of one. A directory is walked for files whose extension
//! names a container, in path order, optionally shuffled. The extension list is
//! the filter, not a promise: a file that the linked FFmpeg cannot open still
//! ends the run with the media crate's error.

use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

use crate::Failure;

/// The containers offered from a directory, lower-case and without the dot.
///
/// The README's "anything FFmpeg decodes" is wider than any list; this is the
/// set a directory listing is likely to use. A format that is missing here can
/// still be named on the command line.
const MEDIA_EXTENSIONS: &[&str] = &[
    // Video containers.
    "3gp", "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "mts", "ogv", "ts", "vob", "webm", "wmv",
    // Audio containers.
    "aac", "aif", "aiff", "alac", "ape", "flac", "m4a", "mka", "mp3", "oga", "ogg", "opus", "wav", "wma", "wv",
];

/// How a command-line path becomes a queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// How many directory levels below the named directory to walk. `None`
    /// walks to the bottom; `Some(0)` plays only the named directory's files.
    pub depth: Option<usize>,
    /// Shuffle the queue once, before the first item plays.
    pub shuffle: bool,
}

/// Expands one command-line path into the order it plays.
///
/// A directory with no media is a usage error: playing nothing is more likely
/// a mistyped path than an intent.
pub fn queue(path: &Path, options: Options) -> Result<Vec<PathBuf>, Failure> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }

    let mut files = Vec::new();
    walk(path, options.depth, &mut files)?;
    files.sort();
    if options.shuffle {
        shuffle(&mut files);
    }

    if files.is_empty() {
        return Err(Failure::new(2, format!("no playable media in {}", path.display())));
    }
    Ok(files)
}

/// Walks `directory`, descending at most `depth` more levels.
fn walk(directory: &Path, depth: Option<usize>, files: &mut Vec<PathBuf>) -> Result<(), Failure> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        // A symlink could point back up the tree; the queue does not follow
        // them.
        if file_type.is_symlink() {
            continue;
        }
        // Dotfiles and dot-directories (a repository, a trash folder) are not
        // part of a listing the user asked to play.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }

        let path = entry.path();
        if file_type.is_dir() {
            match depth {
                Some(0) => {}
                Some(depth) => walk(&path, Some(depth - 1), files)?,
                None => walk(&path, None, files)?,
            }
        } else if file_type.is_file() && is_media(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn is_media(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            MEDIA_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// Shuffles a queue with a fresh seed. A looped queue calls this at the start
/// of every cycle.
pub fn shuffle(files: &mut [PathBuf]) {
    if files.len() > 1 {
        reorder(files, seed());
    }
}

/// Fisher–Yates over a xorshift stream. A playlist order has no adversary, so
/// the seed only has to vary between runs.
fn reorder(files: &mut [PathBuf], seed: u64) {
    let mut state = seed | 1;
    for index in (1..files.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let pick = (state % (index as u64 + 1)) as usize;
        files.swap(index, pick);
    }
}

/// A seed for [`reorder`]: the OS-seeded hasher keys and the process id. Two
/// players started in the same instant still diverge.
fn seed() -> u64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(u64::from(std::process::id()));
    hasher.finish()
}

#[cfg(test)]
// A test may `expect` with a message; production code may not.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A directory this test owns, removed by [`Scratch::drop`].
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("tmplay-playlist-{}-{unique}", std::process::id()));
            fs::create_dir_all(&path).expect("a scratch directory");
            Self(path)
        }

        fn file(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("a scratch subdirectory");
            }
            fs::write(&path, b"").expect("a scratch file");
            path
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_named_file_is_a_queue_of_one() {
        let scratch = Scratch::new();
        let path = scratch.file("clip.mp4");

        let queue = queue(&path, Options::default()).expect("a file queue");

        assert_eq!(queue, vec![path]);
    }

    #[test]
    fn a_directory_yields_its_media_in_name_order() {
        let scratch = Scratch::new();
        scratch.file("b.mp4");
        scratch.file("a.mkv");
        scratch.file("notes.txt");
        scratch.file("song.flac");

        let queue = queue(scratch.path(), Options::default()).expect("a directory queue");

        assert_eq!(
            queue,
            vec![
                scratch.path().join("a.mkv"),
                scratch.path().join("b.mp4"),
                scratch.path().join("song.flac"),
            ]
        );
    }

    #[test]
    fn a_directory_is_walked_recursively() {
        let scratch = Scratch::new();
        scratch.file("top.mp4");
        scratch.file("album/deep/song.ogg");

        let queue = queue(scratch.path(), Options::default()).expect("a recursive queue");

        assert_eq!(
            queue,
            vec![
                scratch.path().join("album/deep/song.ogg"),
                scratch.path().join("top.mp4"),
            ]
        );
    }

    #[test]
    fn hidden_entries_are_skipped() {
        let scratch = Scratch::new();
        scratch.file(".hidden.mp4");
        scratch.file(".git/tracked.mp4");
        scratch.file("shown.mp4");

        let queue = queue(scratch.path(), Options::default()).expect("a directory queue");

        assert_eq!(queue, vec![scratch.path().join("shown.mp4")]);
    }

    #[test]
    fn an_extension_is_matched_without_regard_to_case() {
        let scratch = Scratch::new();
        scratch.file("LOUD.MP4");
        scratch.file("mixed.FlAc");

        let queue = queue(scratch.path(), Options::default()).expect("a directory queue");

        assert_eq!(
            queue,
            vec![scratch.path().join("LOUD.MP4"), scratch.path().join("mixed.FlAc"),]
        );
    }

    #[test]
    fn a_directory_without_media_is_a_usage_error() {
        let scratch = Scratch::new();
        scratch.file("readme.txt");

        let failure = queue(scratch.path(), Options::default()).expect_err("an empty queue");

        assert_eq!(failure.code, 2);
        assert!(failure.message.contains("no playable media"), "{}", failure.message);
    }

    #[test]
    fn a_depth_of_zero_plays_only_the_named_directory() {
        let scratch = Scratch::new();
        scratch.file("top.mp4");
        scratch.file("album/song.ogg");

        let queue = queue(
            scratch.path(),
            Options {
                depth: Some(0),
                shuffle: false,
            },
        )
        .expect("a shallow queue");

        assert_eq!(queue, vec![scratch.path().join("top.mp4")]);
    }

    #[test]
    fn a_depth_of_one_includes_one_level() {
        let scratch = Scratch::new();
        scratch.file("top.mp4");
        scratch.file("album/song.ogg");
        scratch.file("album/deep/buried.mp3");

        let queue = queue(
            scratch.path(),
            Options {
                depth: Some(1),
                shuffle: false,
            },
        )
        .expect("a one-level queue");

        assert_eq!(
            queue,
            vec![scratch.path().join("album/song.ogg"), scratch.path().join("top.mp4")]
        );
    }

    #[test]
    fn a_seeded_reorder_keeps_every_item_and_repeats() {
        let mut files: Vec<PathBuf> = (0..32).map(|index| PathBuf::from(format!("{index}.mp4"))).collect();
        let original = files.clone();

        reorder(&mut files, 7);
        let shuffled = files.clone();
        let mut multiset = shuffled.clone();
        multiset.sort();
        let mut expected = original.clone();
        expected.sort();
        assert_eq!(multiset, expected);
        assert_ne!(shuffled, original, "the seeded order was not shuffled");

        files = original;
        reorder(&mut files, 7);
        assert_eq!(files, shuffled, "the same seed must repeat the order");
    }

    #[test]
    fn an_empty_or_single_queue_needs_no_shuffle() {
        let mut empty: Vec<PathBuf> = Vec::new();
        reorder(&mut empty, 3);
        assert!(empty.is_empty());

        let mut one = vec![PathBuf::from("only.mp4")];
        reorder(&mut one, 3);
        assert_eq!(one, vec![PathBuf::from("only.mp4")]);

        // The public entry point has the same guard.
        shuffle(&mut empty);
        shuffle(&mut one);
        assert!(empty.is_empty());
        assert_eq!(one, vec![PathBuf::from("only.mp4")]);
    }
}
