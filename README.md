# SunnyStamp

Stamps your signature or logo into the bottom-right corner of every photo in a folder, the
way Lightroom's watermark does, but picks **black or white automatically** for each photo.

- Bring your own watermark: a photo/scan of your signature on white paper, a logo, or a
  transparent PNG. The built-in maker removes the background and makes both colours.
- A short guide walks first-time users through it (reopen it with the **?** button).

- Same size and position as Lightroom Classic's export watermark (fitted to real exports).
- Black/white chosen from the brightness under the signature strokes (equal-contrast rule).
- JPEGs are never fully re-compressed: only the 8×8 blocks under the signature change, and
  every other block plus all metadata (EXIF, XMP, ICC, IPTC) is kept byte-for-byte.
- Fast: about 100 photos/s (750 MB/s) on a 20-thread laptop with Lightroom exports.
- Window app and command line, Windows / macOS / Linux.

## Window

Run `sunnystamp-gui` (or `sunnystamp` with no arguments). The first launch shows a short guide.

1. **Set up watermark…** opens the maker. Open or drop an image of your signature or logo
   and adjust *Remove background*, *Boldness*, *Even out lighting* and *Margin* while
   watching the black/white previews on solid and transparent backgrounds. Then press
   **Use as my watermark**. **Save PNG files…** keeps a copy of both versions.
2. Drop a folder on the window or click **Choose folder…**.
3. Check the preview: ◀ ▶ step through photos and show the chosen ink.
4. **Stamp**. Output goes to a `watermarked` subfolder by default.

Until you set up your own, a sample signature is used.

## Your watermark

The maker accepts:
- **Dark ink on white paper**: a scan or a phone photo. Shadows and uneven lighting are
  evened out and the paper becomes transparent.
- **Light ink on a dark background**: detected and inverted.
- **A transparent PNG** (black or white artwork): its transparency is kept and the other
  colour is generated.

The result is trimmed to the artwork plus a margin. It's saved per user, and used by both
the window and the command line:
Windows `%APPDATA%\SunnyStamp`, macOS `~/Library/Application Support/SunnyStamp`,
Linux `~/.config/sunnystamp`.

## Command line

```
sunnystamp <folders or files...> [options]

  -o, --out <DIR>        output folder (default: "watermarked" subfolder next to the photos)
      --subfolder <NAME> name of that subfolder
      --in-place         overwrite the originals
  -c, --color <MODE>     auto | white | black            (default auto)
  -t, --threshold <0-255> background level above which black is used
                         (default: equal contrast for the two inks, ~141 for the bundled PNGs)
      --size <PCT>       PNG canvas width, % of the short edge   (default 21.54)
      --inset-x <PCT>    gap to the right edge, % of short edge  (default 0.62)
      --inset-y <PCT>    gap to the bottom edge, % of short edge (default 1.10)
      --white/--black <PNG>  watermark PNGs for this run (default: your saved one);
                         give just one and the other colour is made from it
      --make-watermark <IMAGE>  make <name>-black.png + <name>-white.png from a
                         signature/logo image (into --out or next to it), then exit
      --set-watermark <IMAGE>   same, but save it as your watermark
      --reset-watermark  go back to the built-in sample
      --cleanup <0-1>    maker: how much faint background to remove (default 0.3)
      --strength <0-1>   maker: stroke boldness (default 0.5)
  -r, --recursive        include subfolders
  -j, --jobs <N>         threads (0 = all cores)
      --force            re-stamp photos already stamped by SunnyStamp
  -n, --dry-run          only report the colour per photo
      --exact            always use the bit-exact libjpeg path (about 3x slower)
      --max-mem <MB>     memory budget for photos in flight (default 4096)
  -q, --quiet            only print failures and the summary
```

Examples:
- `sunnystamp --set-watermark signature.jpg` once, then
- `sunnystamp "D:\Exports\Wedding" -r` → `D:\Exports\Wedding\watermarked\...`

Exit code is 0 on success and 2 if any file failed. Photos stamped by SunnyStamp get a JPEG
comment marker, so running it twice skips them.

## How it works

**Placement.** Sizes are fractions of the photo's *short* edge and apply to the whole PNG
canvas including its transparent padding, as Lightroom does. The defaults came from fitting
the signature template to Lightroom exports (correlation 0.94–0.99; moving it 4 px either
way doubles the error). EXIF orientation is honoured: the signature lands bottom-right as
the photo is *displayed*.

**Colour.** The mean brightness (in linear light) under the signature strokes and a small
margin around them is compared with the level where white and black ink have equal
WCAG-style contrast. The inks' own average colours are used, so custom PNGs adapt.

**JPEG fast path ("splice").** For baseline JPEGs (what Lightroom, cameras and phones write):
- With restart markers (Lightroom puts one on every block row), it jumps straight to the
  first row the signature touches by scanning back from the end of the file. Nothing above
  is decoded at all.
- Without them, it Huffman-decodes down to that row only to find the bit position.
- It then decodes the bottom strip, blends the signature into the DCT blocks it covers,
  re-quantises them with the file's own tables, re-encodes the strip, and copies everything
  above it verbatim.
- If the strip needs a Huffman code the file's tables lack, the code is added when the table
  has free code space (lossless). Otherwise the edited blocks are re-coded with the
  least-error values the table can express (a small dynamic programme per block). Files
  where any block would move more than RMS 2 levels go to the exact path instead (about 7%
  of Lightroom exports).

Measured against the exact path on 477 test photos: 250 identical, and on the rest the worst
8×8 block differs by RMS 0.6 levels (median), 2.5 at most, with no pixel more than 7/255.
Use `--exact` / "Exact mode" if you want bit-exact re-quantisation every time.

**JPEG exact path.** libjpeg (mozjpeg) reads all DCT coefficients, the same block edit is
applied, and the coefficients are written back with optimised Huffman tables. Used for
progressive, unusual or CMYK-free files the splice skips, and in exact mode.

**PNG / TIFF.** Decoded, blended and re-encoded losslessly (8- and 16-bit, alpha kept;
ICC profile kept for PNG).

## Building

Needs Rust (stable) and a C compiler. `nasm` enables libjpeg's SIMD.

```
cargo build --release      # target/release/sunnystamp(.exe) and sunnystamp-gui(.exe)
./build.ps1                # Windows: test, build, copy to dist\SunnyStamp
```

`.github/workflows/build.yml` builds Windows x64, Linux x64 and a universal macOS
`SunnyStamp.app` on every `v*` tag (and on demand) and attaches them to a GitHub release. The
macOS app is unsigned, so the first launch needs right-click → Open.

Debugging: `SUNNYSTAMP_DEBUG=1` prints why the fast path fell back; `SUNNYSTAMP_NO_SPLICE=1`
forces the exact path; `SUNNYSTAMP_DEBUG_MAKER=<image>` opens the window straight into the
maker.

## Source map

| File | What |
| --- | --- |
| `src/maker.rs`, `src/maker_ui.rs` | watermark maker (background removal, both colours) and its screen |
| `src/config.rs` | per-user saved watermark and guide flag |
| `src/wm.rs` | watermark PNGs, resizing (mip levels), placement, orientation, colour choice |
| `src/region.rs` | the DCT-domain edit shared by both JPEG paths |
| `src/splice.rs` | baseline JPEG fast path: Huffman decode/encode, restart handling, table fitting |
| `src/jpeg.rs` | libjpeg path, frame header scan, fast preview decode |
| `src/generic.rs` | PNG / TIFF |
| `src/batch.rs` | folder scan, memory budget, parallel loop, atomic writes |
| `src/gui.rs`, `src/main.rs` | window and command line |
