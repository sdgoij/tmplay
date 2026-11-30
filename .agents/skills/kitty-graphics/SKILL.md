---
name: kitty-graphics
description: Add or change a command in crates/kitty. Use when encoding a kitty graphics-protocol APC, debugging a frame not appearing, choosing placement or deletion keys, chunking a payload, or writing the conformance test for a protocol command.
---

# Kitty graphics protocol in tmplay

`CONTRIBUTING.md` states the rules; this is the procedure. The specification is
the oracle: <https://sw.kovidgoyal.net/kitty/graphics-protocol/>.

`crates/kitty` is pure. It builds `ESC _ G <control> ; <payload> ESC \` bytes and
returns them; the terminal crate writes them. If a change needs to read a reply,
write a byte, or wait, it belongs to `terminal`, not here.

## Add or change a command

1. Look up the action in the control-data reference. Write down every key the
   command needs and the default for every key it omits.
2. Add a method or a field to the existing builder. Keep the key order stable:
   the tests assert the whole APC, not a set of keys.
3. Validate the input before building bytes. A raw payload must be exactly
   `width * height * bytes_per_pixel`; an `f=100` payload must start with the
   PNG signature; an id must be non-zero.
4. Add a conformance test whose expected bytes come from the specification's
   text or example, not from running the encoder. If the specification has no
   example, compute the base64 by hand and show the arithmetic in the test.
5. If the command chunks a payload, add or extend the property that reassembles
   arbitrary frames and asserts the chunk limits.
6. Run `just test-crate kitty` and then `just gate`.

## tmux passthrough

Inside a tmux pane (`$TMUX` set) an APC must be wrapped in tmux's DCS, or tmux
consumes it: `ESC P tmux;` + the APC with every `ESC` doubled + `ESC \`.
`kitty::passthrough` is that byte transform; it wraps one APC or a batch and
never parses the run. The terminal crate wraps its graphics queries; the
player's renderer wraps each transmitted/delete run. tmux 3.3+ with
`set -g allow-passthrough on` is required. The reply decides whether kitty is
usable (ADR 007); do not add a `tmux -V` subprocess.

## The invariants

- Payload chunks are at most 4096 base64 bytes and a multiple of 4 except the
  last. Only the first APC carries the full control data; continuations carry
  `m` and optionally `q`.
- Compression happens before base64: zlib first, then base64, then chunking.
- A compressed PNG (`f=100,o=z`) must carry `S=<uncompressed PNG size>`.
- `i` and `I` (image id and image number) are mutually exclusive; send one.
- Image and placement ids are `1..=u32::MAX`. Zero means "no id".
- `a=T` transmits and places; `a=t` transmits only; a later `a=p` places.
  Retransmitting an id deletes the old image and all its placements.
- `C=1` leaves the cursor alone. Without it the terminal moves the cursor by the
  placement rectangle, which makes the next frame land somewhere else.
- `N=1` is the transient hint. Use it for a frame that will be replaced.
- `q=2` silences both success and error replies; use it for every media frame.
  `q=1` keeps errors; use it for setup so a rejected key is visible.
- Deletion: `d=i` removes placements but keeps data; `d=I` frees data too.
  The player uses `d=I` on exit.
- The support query is exactly
  `i=31,s=1,v=1,a=q,t=d,f=24;AAAA`, followed by `CSI c`. A graphics reply
  before the device-attributes reply means support; the reverse means no.
- Feature queries require an `i`; `e=T` asks about transmit-and-display,
  `e=f`/`e=a`/`e=c` about animation, `U=1` about placeholders.

## Traps that cost time

- **A chunk that is not a multiple of 4.** Base64 output is always a multiple of
  4; a 4096-byte chunk preserves that. A hand-sliced chunk in the middle breaks
  the decoder.
- **Putting `f=`, `s=` or `i=` on a continuation.** Only `m` and optionally `q`
  are legal there.
- **Forgetting the `m=0` on the last chunk.** The terminal waits forever for the
  rest of the image.
- **Assuming a re-transmit keeps the placement.** The specification deletes it;
  `a=T` creates the replacement, but `a=t` alone shows nothing.
- **Omitting `C=1`.** The cursor walks right and down after each placement.
- **Sending the query without `CSI c`.** There is no negative answer; the
  device-attributes reply is what makes silence meaningful.
- **Treating a feature-query timeout as support.** It is unknown, not yes.
- **Forgetting tmux.** Inside tmux every `ESC` in the APC is doubled and the
  whole APC is wrapped in `ESC P tmux; … ESC \`; `allow-passthrough` must be on.

## Verify

```sh
just test-crate kitty
just test-crate kitty -- --nocapture   # when a byte string is the failure
```

A test that compares only `contains("i=1")` is not a conformance test. Assert
the whole APC, including the terminator, for at least one case per action.
