//! The files a command line names, in the order they play.
//!
//! A file is a queue of one. A directory is walked for files whose extension
//! names a container, in path order, optionally shuffled. A named playlist
//! (M3U/M3U8, PLS, XSPF or WPL) expands into its entries, and a playlist met
//! during a walk expands in place. The extension list is the filter, not a
//! promise: a file that the linked FFmpeg cannot open still ends the run with
//! the media crate's error.

mod format;

use std::collections::HashSet;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

use player::status::sanitise;

/// Why a command line produced no queue.
#[derive(Debug)]
pub enum Error {
    /// The path yielded no playable file; the message is user-facing.
    Empty(String),
    /// A playlist named on the command line could not be read.
    Unreadable(String),
    /// A filesystem read failed while building the queue. The binary maps it
    /// the way it maps every other I/O error; the queue does not own exit codes.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty(message) | Self::Unreadable(message) => formatter.write_str(message),
            Self::Io(error) => write!(formatter, "I/O failed: {error}"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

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

/// The playable files a command line names, and what was skipped on the way.
#[derive(Debug, Default)]
pub struct Queue {
    pub files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

/// Expands one command-line path into the order it plays.
///
/// A path that yields no media is a usage error: playing nothing is more
/// likely a mistyped path than an intent.
pub fn queue(path: &Path, options: Options) -> Result<Queue, Error> {
    let mut expander = Expander::default();
    if path.is_dir() {
        expander.walk(path, options.depth)?;
    } else if format::Kind::from_path(path).is_some() {
        expander.playlist(path, true)?;
    } else {
        expander.files.push(path.to_path_buf());
    }

    if expander.files.is_empty() {
        let mut message = format!("no playable media in {}", path.display());
        if let Some(warning) = expander.warnings.first() {
            message.push_str(": ");
            message.push_str(warning);
        }
        return Err(Error::Empty(sanitise(&message)));
    }
    if options.shuffle {
        shuffle(&mut expander.files);
    }
    Ok(Queue {
        files: expander.files,
        warnings: expander.warnings,
    })
}

/// Builds the queue from one root, carrying the warnings it collected.
#[derive(Default)]
struct Expander {
    files: Vec<PathBuf>,
    warnings: Vec<String>,
    /// The playlists being expanded. A reference cycle stops here instead of
    /// recursing forever; a playlist named twice in sequence is still played
    /// twice.
    visiting: HashSet<PathBuf>,
}

impl Expander {
    fn warn(&mut self, message: String) {
        // A playlist supplies these strings; control characters must not reach
        // the terminal as escape data, even on stderr.
        self.warnings.push(sanitise(&message));
    }

    /// Walks `directory`, descending at most `depth` more levels.
    fn walk(&mut self, directory: &Path, depth: Option<usize>) -> Result<(), Error> {
        // A directory listing has no inherent order. Sorting each level keeps
        // the queue stable while a playlist's own order survives intact.
        let mut entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let file_type = entry.file_type()?;
            // A symlink could point back up the tree; the queue does not
            // follow them.
            if file_type.is_symlink() {
                continue;
            }
            // Dotfiles and dot-directories (a repository, a trash folder) are
            // not part of a listing the user asked to play.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }

            let path = entry.path();
            if file_type.is_dir() {
                match depth {
                    Some(0) => {}
                    Some(depth) => self.walk(&path, Some(depth - 1))?,
                    None => self.walk(&path, None)?,
                }
            } else if file_type.is_file() && (format::Kind::from_path(&path).is_some() || is_media(&path)) {
                self.file(&path);
            }
        }
        Ok(())
    }

    /// A file met by a walk or named inside another playlist.
    fn file(&mut self, path: &Path) {
        if format::Kind::from_path(path).is_some() {
            match self.playlist(path, false) {
                Ok(()) => {}
                // A nested playlist never reports a hard failure; keep the arm
                // exhaustive without discarding a possible message.
                Err(error) => self.warn(error.to_string()),
            }
        } else {
            self.files.push(path.to_path_buf());
        }
    }

    /// Expands a playlist. A named playlist's read error ends the run; one met
    /// during a walk or inside another playlist is a warning and is skipped.
    fn playlist(&mut self, path: &Path, required: bool) -> Result<(), Error> {
        // `canonicalize` makes a self-reference match the path that is already
        // being expanded; a missing or inaccessible path keeps its own form,
        // and the read below reports it.
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !self.visiting.insert(key.clone()) {
            self.warn(format!("{}: playlist cycle; skipped", path.display()));
            return Ok(());
        }
        let result = self.expand(path, required);
        self.visiting.remove(&key);
        result
    }

    fn expand(&mut self, path: &Path, required: bool) -> Result<(), Error> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if required => {
                return Err(Error::Unreadable(sanitise(&format!("{}: {error}", path.display()))));
            }
            Err(error) => {
                self.warn(format!("{}: {error}", path.display()));
                return Ok(());
            }
        };
        let Some(kind) = format::Kind::from_path(path) else {
            return Ok(());
        };
        let text = String::from_utf8_lossy(&bytes);

        // An HLS manifest shares the `.m3u8` extension but is one stream, not
        // a list of files to play one by one.
        if format::is_stream_manifest(kind, &text) {
            self.files.push(path.to_path_buf());
            return Ok(());
        }

        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        for location in format::locations(kind, &text) {
            let local = match format::resolve(&location) {
                Ok(local) => local,
                Err(reason) => {
                    self.warn(format!("{}: {reason}", path.display()));
                    continue;
                }
            };
            let local = if local.is_absolute() {
                local
            } else {
                directory.join(local)
            };
            if !local.is_file() {
                self.warn(format!(
                    "{}: {} is not a file; skipped",
                    path.display(),
                    local.display()
                ));
                continue;
            }
            self.file(&local);
        }
        Ok(())
    }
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

/// Why one item's playback loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Departure {
    /// The item finished (or the file ended with `--loop` off).
    End,
    Quit,
    Next,
    Previous,
}

/// The next item, or `None` when the run is over.
pub fn advance(departure: Departure, index: usize, total: usize, looping: bool) -> Option<usize> {
    match departure {
        Departure::Quit => None,
        // An explicit key wraps; reaching the end of a queue wraps only when
        // the queue itself was asked to loop.
        Departure::Previous => Some((index + total - 1) % total),
        Departure::Next => Some((index + 1) % total),
        Departure::End if index + 1 >= total => looping.then_some(0),
        Departure::End => Some(index + 1),
    }
}

/// Whether this departure begins another pass over the queue. Only an
/// automatic end-of-queue wrap counts; an explicit `>` is navigation, not a
/// new cycle, so a shuffled queue keeps the order that key was pressed in.
pub fn starts_new_cycle(departure: Departure, index: usize, total: usize, looping: bool) -> bool {
    departure == Departure::End && looping && total > 1 && index + 1 >= total
}

/// The queue position and the file name for the status row.
pub fn item_label(path: &Path, index: usize, total: usize) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy());
    let name = sanitise(&name);
    if total > 1 {
        format!("{}/{} {name}", index + 1, total)
    } else {
        name
    }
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
            self.write(relative, b"")
        }

        fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("a scratch subdirectory");
            }
            fs::write(&path, contents).expect("a scratch file");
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

    fn files(path: &Path, options: Options) -> Vec<PathBuf> {
        queue(path, options).expect("a queue").files
    }

    fn empty_message(error: Error) -> String {
        match error {
            Error::Empty(message) => message,
            other => panic!("expected an empty queue, got {other:?}"),
        }
    }

    fn unreadable_message(error: Error) -> String {
        match error {
            Error::Unreadable(message) => message,
            other => panic!("expected an unreadable path, got {other:?}"),
        }
    }

    #[test]
    fn a_named_file_is_a_queue_of_one() {
        let scratch = Scratch::new();
        let path = scratch.file("clip.mp4");

        assert_eq!(files(&path, Options::default()), vec![path]);
    }

    #[test]
    fn a_directory_yields_its_media_in_name_order() {
        let scratch = Scratch::new();
        scratch.file("b.mp4");
        scratch.file("a.mkv");
        scratch.file("notes.txt");
        scratch.file("song.flac");

        assert_eq!(
            files(scratch.path(), Options::default()),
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

        assert_eq!(
            files(scratch.path(), Options::default()),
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

        assert_eq!(
            files(scratch.path(), Options::default()),
            vec![scratch.path().join("shown.mp4")]
        );
    }

    #[test]
    fn an_extension_is_matched_without_regard_to_case() {
        let scratch = Scratch::new();
        scratch.file("LOUD.MP4");
        scratch.file("mixed.FlAc");

        assert_eq!(
            files(scratch.path(), Options::default()),
            vec![scratch.path().join("LOUD.MP4"), scratch.path().join("mixed.FlAc"),]
        );
    }

    #[test]
    fn a_directory_without_media_is_a_usage_error() {
        let scratch = Scratch::new();
        scratch.file("readme.txt");

        let message = empty_message(queue(scratch.path(), Options::default()).expect_err("an empty queue"));

        assert!(message.contains("no playable media"), "{message}");
    }

    #[test]
    fn a_depth_of_zero_plays_only_the_named_directory() {
        let scratch = Scratch::new();
        scratch.file("top.mp4");
        scratch.file("album/song.ogg");

        assert_eq!(
            files(
                scratch.path(),
                Options {
                    depth: Some(0),
                    shuffle: false,
                },
            ),
            vec![scratch.path().join("top.mp4")]
        );
    }

    #[test]
    fn a_depth_of_one_includes_one_level() {
        let scratch = Scratch::new();
        scratch.file("top.mp4");
        scratch.file("album/song.ogg");
        scratch.file("album/deep/buried.mp3");

        assert_eq!(
            files(
                scratch.path(),
                Options {
                    depth: Some(1),
                    shuffle: false,
                },
            ),
            vec![scratch.path().join("album/song.ogg"), scratch.path().join("top.mp4")]
        );
    }

    #[test]
    fn an_m3u_resolves_relative_entries_against_its_directory_in_play_order() {
        let scratch = Scratch::new();
        scratch.file("music/first.mp3");
        scratch.file("music/second.mp3");
        let list = scratch.write(
            "music/list.m3u",
            "#EXTM3U\n#EXTINF:1,First\nfirst.mp3\n\n#EXTINF:2,Second\nsecond.mp3\n",
        );

        assert_eq!(
            files(&list, Options::default()),
            vec![
                scratch.path().join("music/first.mp3"),
                scratch.path().join("music/second.mp3"),
            ]
        );
    }

    #[test]
    fn a_playlist_entry_that_is_itself_a_playlist_is_expanded() {
        let scratch = Scratch::new();
        scratch.file("one.mp3");
        scratch.file("two.mp3");
        scratch.write("inner.m3u", "two.mp3\n");
        let outer = scratch.write("outer.m3u", "one.mp3\ninner.m3u\n");

        assert_eq!(
            files(&outer, Options::default()),
            vec![scratch.path().join("one.mp3"), scratch.path().join("two.mp3")]
        );
    }

    #[test]
    fn a_playlist_cycle_is_broken_with_a_warning() {
        let scratch = Scratch::new();
        scratch.file("song.mp3");
        scratch.write("a.m3u", "b.m3u\nsong.mp3\n");
        let b = scratch.write("b.m3u", "a.m3u\n");

        let queue = queue(&b, Options::default()).expect("the cycle still yields a queue");

        assert_eq!(queue.files, vec![scratch.path().join("song.mp3")]);
        assert!(
            queue.warnings.iter().any(|warning| warning.contains("cycle")),
            "{:?}",
            queue.warnings
        );
    }

    #[test]
    fn a_network_entry_is_skipped_with_a_warning() {
        let scratch = Scratch::new();
        scratch.file("local.mp3");
        let list = scratch.write(
            "mixed.m3u",
            "http://example.invalid/song.mp3\nlocal.mp3\nfile:///nowhere/missing.mp3\n",
        );

        let queue = queue(&list, Options::default()).expect("a queue");

        assert_eq!(queue.files, vec![scratch.path().join("local.mp3")]);
        assert!(
            queue.warnings.iter().any(|warning| warning.contains("http")),
            "{:?}",
            queue.warnings
        );
    }

    #[test]
    fn a_directory_walk_expands_a_playlist_in_place() {
        let scratch = Scratch::new();
        scratch.file("a.mp3");
        scratch.file("z.mp3");
        scratch.write("m.m3u", "z.mp3\na.mp3\n");

        assert_eq!(
            files(scratch.path(), Options::default()),
            vec![
                scratch.path().join("a.mp3"),
                // The playlist sorts as `m.m3u`, between `a.mp3` and `z.mp3`,
                // and keeps its own order.
                scratch.path().join("z.mp3"),
                scratch.path().join("a.mp3"),
                scratch.path().join("z.mp3"),
            ]
        );
    }

    #[test]
    fn a_named_playlist_with_no_local_entry_is_a_usage_error() {
        let scratch = Scratch::new();
        let list = scratch.write("remote.m3u", "https://example.invalid/song.mp3\n");

        let message = empty_message(queue(&list, Options::default()).expect_err("an empty queue"));

        assert!(message.contains("no playable media"), "{message}");
        assert!(message.contains("https"), "{message}");
    }

    #[test]
    fn a_missing_named_playlist_is_an_open_error() {
        let scratch = Scratch::new();
        let list = scratch.path().join("gone.m3u");

        let message = unreadable_message(queue(&list, Options::default()).expect_err("a missing playlist"));

        assert!(message.contains("gone.m3u"), "{message}");
    }

    #[test]
    fn a_control_character_in_a_playlist_entry_is_sanitised() {
        let scratch = Scratch::new();
        let list = scratch.write("evil.m3u", "bad\u{1b}[31m.mp3\n");

        let message = empty_message(queue(&list, Options::default()).expect_err("no playable file"));

        assert!(message.contains("bad?[31m.mp3"), "{message}");
        assert!(!message.contains('\u{1b}'), "{message}");
    }

    #[test]
    fn a_directory_with_a_trailing_separator_is_still_a_directory() {
        let scratch = Scratch::new();
        let song = scratch.file("song.mp3");

        // A shell's tab completion and a quoted path often leave a trailing
        // separator; both spellings must reach the same walk.
        for separator in ['/', std::path::MAIN_SEPARATOR] {
            let trailing = PathBuf::from(format!("{}{separator}", scratch.path().display()));
            assert_eq!(
                files(&trailing, Options::default()),
                vec![song.clone()],
                "separator {separator:?}"
            );
        }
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

    #[test]
    fn a_queue_advances_and_wraps_for_an_explicit_key() {
        assert_eq!(advance(Departure::End, 0, 3, false), Some(1));
        assert_eq!(advance(Departure::End, 2, 3, false), None);
        assert_eq!(advance(Departure::End, 2, 3, true), Some(0));
        assert_eq!(advance(Departure::Next, 2, 3, false), Some(0));
        assert_eq!(advance(Departure::Previous, 0, 3, false), Some(2));
        assert_eq!(advance(Departure::Quit, 1, 3, true), None);
        // One item: the end finishes unless the queue loops.
        assert_eq!(advance(Departure::End, 0, 1, false), None);
        assert_eq!(advance(Departure::End, 0, 1, true), Some(0));
        assert_eq!(advance(Departure::Next, 0, 1, false), Some(0));
    }

    #[test]
    fn only_an_automatic_wrap_starts_a_new_cycle() {
        assert!(starts_new_cycle(Departure::End, 2, 3, true));
        assert!(!starts_new_cycle(Departure::End, 2, 3, false));
        assert!(!starts_new_cycle(Departure::End, 1, 3, true));
        assert!(!starts_new_cycle(Departure::Next, 2, 3, true));
        assert!(!starts_new_cycle(Departure::Previous, 0, 3, true));
        assert!(!starts_new_cycle(Departure::Quit, 2, 3, true));
        // A queue of one loops by seeking, so it never reaches this wrap.
        assert!(!starts_new_cycle(Departure::End, 0, 1, true));
    }

    #[test]
    fn a_queued_label_names_its_position() {
        let path = Path::new("album/song.mp3");
        assert_eq!(item_label(path, 1, 3), "2/3 song.mp3");
        assert_eq!(item_label(path, 0, 1), "song.mp3");
    }

    #[test]
    fn an_io_error_stays_an_io_error() {
        let error = Error::from(std::io::Error::other("boom"));

        assert!(matches!(&error, Error::Io(_)), "{error:?}");
    }
}
