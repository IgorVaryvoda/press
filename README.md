# Press

Audit and optimise a folder of images locally.

The conversion tools on [imageguide.dev](https://www.imageguide.dev/?utm_source=github&utm_medium=readme&utm_campaign=press) post your files
to a worker to do the work. That is fine for one screenshot and wrong for a client
shoot. This does the same job on your computer: auditing, comparing, and converting
do not upload files, and the folder size is bounded by the disk rather than by a
browser tab. Files leave the machine only when you explicitly use a Sirv upload or
run a Studio API tool.

![Press 0.6.6 auditing six product-photo exports, with the folder sidebar and Convert settings open](docs/audit.webp)

Press is the desktop companion to the site and the
[Chrome extension](https://chromewebstore.google.com/detail/hinifcidioledficgenmdncpkifnngap).
The extension audits the images on a page and stops there, because a browser cannot
rewrite your files. This one can.

## Install

On macOS, install the signed app with Homebrew:

```bash
brew install --cask IgorVaryvoda/press/press
```

On Ubuntu 24.04 x86-64, follow the fingerprint-checked setup for the
[signed Press APT repository](https://github.com/IgorVaryvoda/press-packages#ubuntu-2404-x86-64),
then install or update with `sudo apt install press`.

On any other x86-64 Linux, one command installs the AppImage, its menu entry, and
its icon under `~/.local`:

```bash
curl -fsSL https://raw.githubusercontent.com/IgorVaryvoda/press/main/scripts/install.sh | sh
```

With `minisign` (or `rsign`) installed, it verifies the release's minisign
signature against the same public key the updater trusts, and installs nothing if
that fails. Without one, it falls back to the release's `SHA256SUMS`, says so, and
still installs nothing on a mismatch. Read it first if you prefer:
[`scripts/install.sh`](scripts/install.sh).
Remove Press by deleting `~/.local/bin/press`,
`~/.local/share/applications/press.desktop`, and
`~/.local/share/icons/hicolor/512x512/apps/press.png`.

Or download the current installer from [GitHub Releases](https://github.com/IgorVaryvoda/press/releases/latest):

- Linux: `.deb` for Ubuntu 24.04 x86-64, or `.AppImage`
- macOS: `.dmg` for Apple Silicon or Intel
- Windows: `.exe` installer

A hand-downloaded AppImage does not become executable automatically. From its
folder, run `chmod +x press_*.AppImage`, then `./press_*.AppImage`. In Files, the
equivalent is **Properties → Permissions → Allow executing file as program**. The
install script above and the `.deb` both avoid that step.

AppImage, macOS, and Windows builds check the release feed at launch. A persistent,
dismissible notice offers **Download update**, then **Apply and restart** after the
signature is verified. Press waits for your click at each step and refuses to apply
while image or transfer work is active. Reopen the notice from **Menu → Check for
updates…**. Native Linux packages use their package manager. `press update` explicitly
downloads and installs the latest release from the command line.

## Status

Audit, thumbnails, and WebP, AVIF, JPEG XL, and JPEG conversion all work, camera raw
included.
The **Keep** format preserves each source’s format; saved presets let you reuse
your format, quality, size limit, and AVIF speed settings.

For a repeat export, select the images and choose **Update changed** next to
**Show output** in the Convert panel. Press checks the recorded settings and the
contents of each source and output. It creates missing files, refreshes outdated
copies, and leaves matching outputs alone. It reports external edits and existing
files it cannot verify. This action is unavailable when replacing originals.
For product jobs with delivery targets, use the update control on the target row.

After conversion, open **Findings** in the status bar and choose **larger after
conversion** to review files that grew. The list and gallery show the actual
sizes from the run.

```bash
press                                         # empty state: pick or drop
press ~/path/to/folder                        # audit, in a window
press ~/photo.jpg                             # straight into the comparison
press audit ~/path/to/folder                  # read-only terminal audit
press audit ~/path/to/folder --json           # stable, agent-friendly report
press audit ~/path/to/folder --no-subfolders  # this folder only, as the window opens it
press convert ~/path/to/folder                # convert to WebP, no window
press convert ~/path/to/folder --format avif --max-edge 1600 --quality 60
press convert ~/path/to/folder --format jxl --lossless
press convert ~/path/to/folder --output ~/build/images   # write somewhere else
press convert ~/path/to/folder --skip-existing           # only sources that changed
press convert ~/path/to/folder --dry-run                 # plan and project, write nothing
press convert ~/path/to/folder --only big.png --json     # just these files, same mirror
press compare ~/photo.jpg --format avif --quality 60 --out pair.png  # size, PSNR, side by side
press ai remove-background ~/photo.jpg       # local model, PNG into optimized/
press sirv push ~/path/to/folder --remote /photos --allow-upload  # public; consent each run
press studio run --tool background-removal --image ~/photo.jpg --allow-upload --allow-spend
press check ~/path/to/folder --requirements-file ./requirements.json --json
press update                                    # install the latest signed release
```

`press --help` is the complete command reference; `press <command> --help` lists only
the options that command accepts. `audit` never writes. `convert`
writes mirrored output under `optimized/`, or under `--output`/`-o` when you name a
folder; the older `PATH --convert --avif` form remains compatible.
`--skip-existing` checks recorded outputs against the effective recipe and the
available source content hash, so changed settings or detected source edits require
another conversion. Older outputs without a record use timestamps. Each skipped
file has a named reason in the JSON report; externally changed outputs retain the
existing ownership checks.
`--dry-run` writes nothing: it reports the name each file would be written to and
projects the total from the same sample the window's estimate uses. With `--json`, stdout contains one document with
exact byte counts, per-file findings or conversion outcomes, and named failures.
The audit document carries `schema_version: 1`; convert carries `schema_version: 2`,
whose `output` is null and whose `error` names the reason when the destination
never established. An invalid invocation under `--json` is one document too, with
`status: "failed"` and the `error`. Diagnostics stay on stderr; `convert --json
--progress` adds one stderr line per finished file. Exit `0` means complete success,
`1` means a partial audit or conversion, and `2` means an invalid invocation.

The repo includes an Agent Skill at `.agents/skills/press-cli/SKILL.md`, discovered
automatically by Codex when it runs here. Installed builds also carry the same text:
`press skill` prints it for use by agents in another workspace, and `press skill
<topic>` prints the pages it keeps out of the core (`plans`, `check`, `handoff`,
`studio`, `sirv`).

`press check <file-or-folder> --requirements-file <local-spec> [--json]` inspects
actual output bytes against one bounded, user-authored requirements snapshot. It
reports relative names, content-derived format, dimensions, byte counts and hashes;
it does not contact a retailer or treat a local report as approval. The bundled
technical subset records required unsupported checks as `not_checked`, so an
incomplete inspection cannot claim all required checks passed.

The current local workbench checkpoint includes the reviewed F1/F2/F3 subset and
D2 requirements checks. F3 visibility and native export were demonstrated on
Linux; keyboard action focus still needs follow-up. A2/A3 saved-plan execution,
the D1 GUI target journey, D3 preparation and maintained packs, and HEIF support
are not landed. The ImageGuide extension has landed its Press export, and this
checkpoint adds the review half of the desktop side; H2 preparation and H3
browser delivery and re-audit are not landed. These local results do not claim a
complete UI, all-platform support, marketplace approval, or a live service.

`press handoff` validates an imported ImageGuide report and can inspect mappings
under an explicitly chosen local root. The window can now review one too:
**Import ImageGuide report…** in the job menu opens a report, matches it against
one folder you choose, and lets you confirm each resource's local source against
the bytes on disk. That review prepares nothing and converts nothing, and it
does not survive closing the app. `press supplier` and `press studio` provide
local service rehearsals with explicit `--fake` scripts. They do not submit to a
retailer, upload images, run hosted AI or spend credits. See the
[execution ledger](docs/workbench-execution-plan.md#september-8-closeout-checkpoint)
for the implemented slices and remaining integration work.

Launched with no path it opens on an empty state: **Open folder…**, **Open images…**,
or drop one folder or any number of images onto the window. The compact source menu
stays in the toolbar afterwards, so you can change source without restarting.
Picking a new one drops every thumbnail and result belonging to the old one, because
a stale saving next to a new file is a lie.

The window reads the current folder only until the **Subfolders** chip in the header
is on; then it walks the whole tree like the terminal does, names rows relative to the
folder, shows a running count while it looks, and can be cancelled. The choice is
remembered. Breadcrumbs, search, and the folder tree make moving between folders
quick either way. Terminal `audit` and `convert` walk subfolders unless
`--no-subfolders` is given, and both say which they did (`subfolders` in JSON).
Images list heaviest first, because that is where the work is.

| Column | Meaning |
|---|---|
| Thumbnail | Decoded off the main thread, only for rows the viewport asked for |
| Format | The real format, read from the file's magic bytes, not its extension |
| Size | Pixel dimensions |
| File size | Bytes on disk |
| Bytes per pixel | Bytes on disk per output pixel — off by default, shown as `B/px` |

Columns are chosen from the icon at the right end of the header, and the choice is
remembered.

**Format is read from the content.** That column disagreeing with the file extension
is a finding, not a display bug. The first folder this was pointed at —
`imageguide/public` — held 169 files named `.webp`, and 59 of them were PNG.

`B/px` is the quick read on whether a file is carrying weight it does not need. A
photographic JPEG sits near 0.2. A screenshot saved as PNG can be ten times that. It
is the sharpest number here and the least legible one, so it starts switched off and
a file carrying too much says `heavy` in its own row instead. That word needs a file
worth converting behind it: a 44-byte sliver has an enormous ratio and nothing to
give back, so the finding ignores anything under 32 KB or 64x64 px.

**Camera raw is read with [FlashRaw](https://flashraw.ybouane.com).** NEF, CR2, CR3,
ARW, RAF, DNG, ORF, RW2, PEF and the rest are listed at their real sensor size, not
as the 160x120 preview a TIFF header read returns. Thumbnails come from the camera's
embedded JPEG. Conversion develops the sensor data to sixteen-bit sRGB with the camera's
crop and orientation, then takes its tone curve from the camera's own embedded JPEG, so
the result looks like what the camera showed at the full sensor size. Nikon High Efficiency NEF, whose sensor data FlashRaw cannot read, converts
from its full-size embedded JPEG instead. A raw file that will not open is named
with the other unreadable files.

**HEIC and HEIF are counted, not listed.** `.heic`, `.heif`, `.hif`, `.avci` and
`.heix` — what a recent iPhone writes by default — have no decoder here yet, so
nothing can be measured about them. They are counted, so a folder straight off a
phone says how many it holds instead of opening empty.

On macOS, nested packages such as Photos libraries and application bundles are
counted and skipped for the same reason: their internal assets are not web-delivery
images. Pointing Press directly at a package still scans it.

The list is virtualised, and a row's thumbnail is decoded only once it has been on
screen. A folder of 6,000 images does not decode 6,000 files.

Reading headers only is deliberate. Decoding a 6000px JPEG to learn that it is 6000px
wide costs a hundred times what reading its header costs, and a shoot folder holds
thousands of them.

## Sirv Studio API

**Studio** runs five image-producing Studio tools directly from Press: Image to
Image, Background Removal, Background Replace, Image Upscale 2×, and Product
Lifestyle. The prompt field appears only for tools that need one.

Choose **AI operations** while previewing an image or a completed local result, then
create a key in [Studio API settings](https://www.sirv.studio/settings/api?utm_source=github&utm_medium=readme&utm_campaign=press-studio), paste it into the rail, and run the tool. Press verifies and
saves the key owner-only on Unix. It uploads accepted images unchanged. If Studio
does not accept the container, Press prepares an in-memory lossless WebP copy. If
meeting Studio's 20 MB limit needs lossy compression or smaller dimensions, Press
names the proposed size and asks once before uploading. The source is never changed
and the temporary upload copy is never kept as output.

Press calls the authenticated REST endpoint, downloads the result, and opens the
real file beside the original. **Keep** retains it in the output folder; **Discard**
removes it. No Sirv folder pairing or browser handoff is involved.

A normal audit, comparison, or conversion makes no Studio request. Only pressing
the Studio run button uploads an image.

## Optional Sirv sync

Open the Sirv folder browser, choose a remote folder, and pair it with the current
local folder. The audit then stays visibly paired, with filters for files that are
local-only, different, or Sirv-only. **Push** uploads all missing local originals.
**Pull** downloads all missing remote files. Replacing different files requires a
second confirming click. Transfer progress names the current file and retains named
failures; **Stop** prevents the next file from starting. Refresh, change-folder, and
unpair controls stay in the audit instead of hiding inside the folder browser. Like
the local audit, pairing compares the current folder only, not its subfolders.

A completed conversion can publish its outputs to `optimized/` in the paired Sirv
folder and copy responsive image markup.

The comparison has two local actions that never upload the source:
**Remove background** uses BiRefNet Lite and **Upscale 4×** uses tiled Real-ESRGAN.
Packaged macOS builds include the pinned vision.cpp runtime. Linux x64 downloads a
checksum-verified copy on first use. Both download only the selected model (up to
104 MB total for background removal or 49 MB for upscaling). A finished model run
opens its result for you to **Keep** or **Discard**. Results are lossless PNGs in the
output folder; an existing result is never replaced. Other builds can
point `PRESS_VISION_CLI` at a local vision.cpp build.

Sirv credentials stay in the platform config directory. The credentials
file is written owner-only on Unix systems. Changing credentials or opening another
local folder retires the old remote listing and pairing. No Sirv request happens as
part of a normal audit, comparison, or conversion.

## Converting

The selection bar along the foot of the window holds the local verbs: **Convert** and the two
local models. Choosing one opens a rail on the right with that operation's own
settings and the button that commits it — for Convert, the
preset chooser, format, quality and size limit, with the projected saving above the button.
The preset menu can save your settings for later runs; destination and replace mode
stay separate from a preset.
Hosted Studio operations appear in the preview where one exact image or completed
local result supplies their context.
`press convert` does the same work without a window.

Files are written to `optimized/` inside the folder, mirroring its subfolder layout.
**Change** in the rail picks a different destination — a staging folder, a share, a
build tree — and the choice is remembered and follows you to the next folder.
In this copy workflow, sources are never touched, and the output folder is excluded
from later scans so a
second run does not offer to convert its own output.

**Replace originals in place** is a separate, opt-in mode. Press keeps the
originals in `press-originals/`; `press restore` can put them back.

A finished run opens on what it produced: each output beside the file it came from,
read off disk rather than encoded again for the preview, with a strip of every file
the run wrote and what each one saved.

![The results of a finished run, with every output in a strip along the foot](docs/results.webp)

WebP encodes up to eight files at once and AVIF encodes two. JPEG XL encodes one file
at a time because jixel uses the machine's cores inside each encode. Each in-flight
file holds a fully decoded image, so those limits bound memory as much as CPU.

**Transparency keeps every alpha value.** A lossy WebP stores alpha in its own
plane, compressed losslessly, so a cut-out's colour pays the quality you asked for
while its edges stay exact. AVIF and JPEG XL keep alpha on their normal paths. An image with an alpha channel that is entirely opaque
is treated as opaque, because that is just an RGB image paying for a fourth channel.

A file that grew is reported as grown rather than hidden. Re-encoding an
already-optimal JPEG usually costs bytes, and that is worth seeing.

### Size first

Most of the weight in a web image is its dimensions, not its format. Re-encoding a
6400px photo as AVIF still hands back a 6400px photo. The **Original / 2400 / 1600 /
1000** buttons cap the longest edge before encoding, and that single setting beats
every format change:

| Same twelve files, q80 | Result |
|---|---|
| WebP, full size | 76.0 MB → 4.6 MB (94%) |
| AVIF, full size | 76.0 MB → 4.1 MB (95%) |
| AVIF, 1600px | 76.0 MB → **1.1 MB (98%)** |

Downscaling is Lanczos3, not the fast filter used for thumbnails — this one gets
shipped, and a soft downscale wastes the bytes it saves. It never scales up: an 800px
source asked to fit 2000px is already inside the budget.

When a size budget is set, the comparison downscales the *original* side too. Holding
a 6400px source against a 1600px export would measure the resize, not the
compression, and the resize is not the part you need to eyeball.

### Audit views

Open the view menu beside the filter box. The button shows the current view.
Choose **List**, **Grid**, **Weight map** or **Test strip**. When you pair a
Sirv folder, choose **Sirv** to compare the two folders side by side.

**Grid** switches the list for a gallery of tiles, virtualised the same way — a folder
of 5,700 images decodes only the tiles on screen. `--grid` opens straight into it.

![Press 0.6.6 showing six selected product-photo exports in the gallery](docs/gallery.webp)

**Weight map** sizes each tile by the original file size. Each group of up to 12
images has its own scale. A minimum tile size keeps small files clickable.
Sort by **File size** to see the largest files first. Hover for the filename
and size, or double-click to open the preview.

![Weight map showing twelve product photos sized by file weight](docs/weight-map.webp)

**Test strip** shows the current image beside a real encode. Compare the same
detail at qualities 40, 60, 80 and 90. Click a sample to set the conversion
quality for the selection. Double-click a detail to zoom in, then drag either
pane to pan both. Each size is for the whole encoded file at the chosen output
dimensions. Previews over 2,048 pixels on the long edge are scaled for display.
The full comparison remains available with Enter.

![Test strip comparing four WebP quality settings on the same detail](docs/test-strip.webp)

Switching views keeps the selection. Previewing writes no output files.

### Before you convert

The Convert sidebar projects the output size and saving for the selected files.
Press encodes a sample in memory and shows how much of the selection it sampled.
The estimate updates when selection, format, quality, size or filter changes,
after a short pause so dragging the slider does not start a run per pixel.

The projection is an estimate. A finished run reports the actual output sizes,
including any files that grew.

### Around the list

Quality is a slider from 1 to 100, with a separate lossless toggle. The box at the
top filters by filename, and narrowing the list narrows what Convert will touch —
converting files you cannot see would be a nasty surprise. Column headers sort. Clicking the active one reverses it; numeric columns open
largest-first and text columns A to Z. Ties fall back to the filename, so equal values
never reshuffle themselves between sorts.

The list takes the keyboard too: arrows and Page Up/Down move, Home and End jump,
Space ticks the row, Enter opens the comparison.

In the comparison, **Escape** closes and the **arrow keys** step to the next image,
which keeps the current format, quality, and size settings — that is the fast way to
sweep a folder for anything the encoder mangles.

The window title follows the folder, a progress bar runs during conversion, and the
tick box in the header row selects or clears everything. Window size and last folder
are remembered between launches. **Show output** appears once a run has written
something.

Failures are named, not counted. Files that will not decode are reported at the top
of the window, and so are the ones a conversion could not read or write — with the
first few filenames, because "3 failed" is not a report.

### Choosing what to convert

Tick rows to convert only those. With nothing ticked, Convert stays disabled; this
keeps estimates and writes limited to files you explicitly selected. On a large
folder you usually want the heaviest files, which are already at the top.

### WebP, AVIF, JPEG XL, or JPEG

64 size-stratified files from a real photo library, at q80 on a 16-thread machine:

| | Result | Wall clock |
|---|---|---|
| WebP | 134.1 MB → 5.4 MB (96%) | 0.67 s |
| AVIF, former rav1e encoder | 134.1 MB → 4.0 MB (97%) | 21.50 s |
| AVIF, current libaom encoder | 134.1 MB → **3.6 MB** (97%) | **9.07 s** |

The current path is 58% faster and 9% smaller than the former rav1e path at matched
visual quality. It uses the system libavif and libaom libraries directly, with libyuv
acceleration where packaged, so there is no subprocess per image.

JPEG XL is available from the same format controls and from `--jxl`. Its jixel
encoder and jxl-oxide decoder are both written in Rust. It supports both lossy
quality levels and true lossless output. Press audits `.jxl` inputs by their contents,
makes thumbnails and comparisons from them, and refuses to flatten an animated JPEG
XL into a still during conversion.

JPEG is available for workflows that need `.jpg` output. **Keep** retains each
source’s format; the CLI equivalents are `--format jpeg` and `--format same`.

AVIF has no lossless option here. Lossless AVIF is routinely larger than the other
lossless options and much slower to produce, so the UI hides that switch for AVIF.

AVIF carries alpha in its own plane, so unlike WebP it needs no transparency special
case. A test encodes a half-transparent image and decodes it back, because a
regression there would silently flatten every cut-out.

## Comparing

Double-click any row, press **Enter**, or pass a single file to preview the original.
Choose **Compare** to inspect it against the selected format at the current quality. The encode happens in memory —
nothing is written, because the point is to decide whether the trade is acceptable
*before* committing to it.

![A fitted original-versus-WebP comparison with a draggable divider](docs/comparison.webp)

**The view opens fitted.** Press **100%** to inspect native pixels, or scroll to pick
another zoom level. The original and result stay registered at every scale.

Drag the divider grip to move the split. With the grip focused, **Left/Right** move
it and **Home/End** show either side. **Drag the image to pan** — both sides move
together, so they never fall out of register. Moving the pointer alone changes nothing.

At q40 on a 12 MB photo the sky goes from grainy to smooth and the file goes to
262 KB. Whether that is a good trade is a judgement, which is why this shows you
rather than tells you.

The bar carries the same verbs as the audit, acting on the image in front of you:
convert it, run either local model on it, or run it through Studio. Arrows step through
the folder without leaving the view.

## Build

```bash
cargo build --release   # fetches the pinned Rust toolchain on first run
cargo test
```

Needs `dav1d` to decode AVIF and libavif with libaom to encode it. The libavif
build must include its dav1d decoder backend because Press selects that backend
explicitly to enforce the native frame-size limit. JPEG XL encoding
and decoding are Rust dependencies. Linux packages also provide libyuv for faster
AVIF pixel conversion:

```bash
sudo pacman -S dav1d libavif aom libyuv                  # Arch and derivatives
sudo apt install libdav1d-dev libavif-dev libaom-dev libyuv-dev
brew install libavif                                     # macOS
```

Nothing in `src/` is platform-specific. One dependency is, and `Cargo.toml` splits
it by target: `rfd`, whose xdg-portal backend keeps GTK out of the Linux build
while the other platforms use their native dialogs by default. gpui's platform
features (`wayland`, `x11`, `font-kit`, `runtime_shaders`) are enabled unconditionally.

Release tags build the Linux, macOS, and Windows installers on their native GitHub
Actions runners and sign each update artifact.

The UI is [GPUI](https://www.gpui.rs) with [gpui-kit](https://github.com/longbridge/gpui-kit)
as the single UI dependency: it re-exports the matching gpui, platform, component
and asset crates together. `Cargo.lock` pins the actual versions; CI builds `--locked`.

## Licence

MIT. See [LICENSE](LICENSE).

The screenshots show Press 0.6.6 on macOS, captured on 8 September 2026 and
compressed to WebP by Press at q90. [Capture details and photo credits](docs/screenshots.md).
