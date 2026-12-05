# AVE

AVE is an agent-first video editor with a Rust backend, a CLI, and a native
[Anomaly Rune](https://github.com/anomalyco/rune) timeline inspector. The CLI and
Rune use the same JSON-RPC API over a local Unix socket.

## Try the first editing workflow

Run these commands from the repository root on macOS or Linux. Install FFmpeg
with the `libx264` encoder and make `ffmpeg` and `ffprobe` available on your PATH.
Start the editing process in one terminal.

```sh
cargo run --locked -- serve
```

In another terminal, create a small video fixture, add it to a project, and read
the saved timeline.

```sh
demo=$(mktemp -d /tmp/ave-demo.XXXXXX)
ffmpeg -nostdin -f lavfi -i 'color=c=blue:s=160x90:r=25:d=1' -c:v mpeg4 "$demo/blue.mov"
cargo run --locked -- create "$demo/demo.ave.json"
cargo run --locked -- add-clip "$demo/blue.mov"
cargo run --locked -- timeline
```

Open the Rune Cut workspace on the same socket. Add video and audio tracks from
the timeline toolbar, change stacking order in the inspector’s **Tracks** tab,
or select a clip on the timeline to trim it and set its track and start. Use
the inspector’s **Clips** tab to select clips by name and start time.
The **Undo** button reverses the last change from either client. Rune picks up
CLI edits automatically. Use **Refresh** to request an immediate update.

```sh
cargo run --locked --manifest-path frontend/Cargo.toml
```

The CLI exposes the same edits. Trim takes source offsets in milliseconds, with
an inclusive start and exclusive end. Reorder uses the clip's stable ID and its
zero-based destination index on a ripple track.

```sh
cargo run --locked -- trim 1 100 800
cargo run --locked -- add-clip "$demo/blue.mov"
cargo run --locked -- reorder 2 0
cargo run --locked -- undo
```

To add layers and place clips explicitly, start with the same demo project. The
new video and audio tracks have IDs 2 and 3 in this example.

```sh
cargo run --locked -- add-track video
cargo run --locked -- add-track audio
cargo run --locked -- place-clip "$demo/blue.mov" 2 250
cargo run --locked -- move-clip 1 2 1500
cargo run --locked -- reorder-track 2 0
```

## Titles and cards

Open **Titles** in Rune to add, edit, or remove a title. The CLI exposes the same
operations. Title IDs are independent of clip and track IDs.

```sh
cargo run --locked -- title add --text 'The countdown' --start-ms 0 --duration-ms 1200 --background '#182238' --weight semibold
cargo run --locked -- title add --text 'Coming soon' --start-ms 1500 --duration-ms 900 --y-percent 82 --size-px 48
cargo run --locked -- title edit 2 --text 'Coming this winter' --color '#FAD85D'
cargo run --locked -- title remove 2
cargo run --locked -- undo
```

Titles are active from their start up to their end in integer milliseconds and
are sampled on the output frame grid. Later titles draw over earlier ones.
A solid background covers the entire canvas to make a card. Timeline audio
continues underneath. Titles can extend a project past the end of its clips.
A title-only project has silent audio and a black canvas behind transparent titles.

The horizontal position anchors the left edge, center, or right edge according
to alignment. The vertical position centers the text block. Both coordinates are
percentages of the canvas, and font size uses a 720p reference. The renderer
respects explicit line feeds and clips text outside the canvas. It uses the
bundled Inter Regular and SemiBold fonts on all hosts. Characters outside the
bundled font's coverage use a missing-glyph placeholder. [Inter typeface](https://rsms.me/inter/) · [Bundled font license](assets/fonts/Inter-LICENSE.txt)

AVE renders text as an image before invoking FFmpeg. Quotes, backslashes,
percent signs, and other punctuation are literal. Text requires at least one
non-whitespace character, supports up to 4096 UTF-8 bytes and 32 lines, and
accepts line feeds as its control characters.

## Transitions

Open **Transitions** in Rune to add a dissolve or fade, adjust its duration, or
remove it. The CLI supports the same operations. For example, clips 1 and 2 must
meet at a cut on the same track for the dissolve below. Clip 1 needs at least
200 ms of unused source after its out point, and clip 2 needs at least 200 ms
before its in point.

```sh
cargo run --locked -- transition dissolve 1 2 400
cargo run --locked -- transition fade-in 1 200
cargo run --locked -- transition resize 1 300
cargo run --locked -- transition remove 1
cargo run --locked -- undo
```

A dissolve samples both clips across the cut without moving either clip or
changing the timeline length. With a duration of 401 ms, its half-open window
starts 200 ms before the cut and ends 201 ms after it. The extra source media
lets the two clips overlap for rendering while their saved placements stay
adjacent. A clip-edge fade occupies the first or last part of the clip. Add a
fade-out and a fade-in at an adjacent cut to dip to black there.

Video fades use black on the clip's own track. Audio fades use a linear gain
ramp to or from silence, and a dissolve crossfades the two clips' audio. Other
tracks and titles keep their existing composition order. Audio track
transitions affect audio only. Video uses the output frame grid, so a transition
shorter than a frame can have an audible fade with no intermediate image.

Transition windows on the same track may touch and must have disjoint interiors.
An edit that would leave an invalid transition is rejected. Remove or resize the
affected transition before moving or trimming the bound clips. The timeline JSON
includes the resolved `start_ms` and `duration_ms` for each transition.

To inspect Rune without opening a window, save the element tree after the
timeline request settles.

```sh
cargo run --locked --manifest-path frontend/Cargo.toml -- --tree "$demo/tree.json" --settle
```

For scripted checks, confirm `settle.ready` and inspect the timeline clips in the tree.

## Preview and export

In Rune, select **Render preview** above the viewer. Use **Play** or
**Pause** once the preview is ready. Drag the timeline ruler to scrub. Native
playback is available on macOS with the pinned Rune version. The rendered MP4
is also available from the CLI.

```sh
cargo run --locked -- preview --wait
cargo run --locked -- export "$demo/final.mp4" --wait
```

Use **Settings** in Rune or the CLI to inspect and change project defaults.
Projects start at 1280×720 and 30 fps. To set up a 1080p60 project, run
`cargo run --locked -- settings --width 1920 --height 1080 --fps 60`.
An export can also override any of those fields for one job, for example
`cargo run --locked -- export "$demo/1080p60.mp4" --wait --width 1920 --height 1080 --fps 60`.

Widths must be even and between 160 and 3840 pixels. Heights must be even and
between 120 and 2160 pixels. Supported frame rates are 24, 25, 30, 50, and
60 fps. Changing defaults is undoable and invalidates previews. It leaves
clip, title, and transition times in milliseconds.

Both commands print job status as JSON. With `--wait`, AVE prints the job ID
to stderr immediately and the terminal status to stdout. A job that does not
succeed returns a failure exit code. Omit `--wait` to get the initial job status
as JSON immediately. Use `job-status ID`, `wait-job ID`, or `cancel-job ID`
from any CLI connected to the same backend.

The backend renders H.264/AAC MP4 with 48 kHz stereo audio. Preview fits the
project aspect ratio inside 640×360, rounds dimensions to even pixels, and uses
the project frame rate. Export uses the resolved job settings. The renderer fits
the first video stream into the
canvas. Gaps and audio-only clips leave lower video layers visible. Areas with
no video are black. The renderer sums the first audio stream from each active
clip at unity gain and saturates peaks at the output range. Gaps are silent.
Audio cuts use the millisecond boundaries, while video cuts are sampled on the
output frame grid.

Previews are temporary and invalidated by a timeline revision change. Exports
keep the timeline snapshot they started with and require a new `.mp4` path in an
existing directory. The destination appears only after a successful render.
The backend runs up to two jobs at once and keeps 32 recent job records.
Jobs and preview files are local to the running backend.

## Project and socket behavior

The default socket is `~/.ave/server.sock`. Set `AVE_SOCKET` in both terminals
to use a different socket. Use a short path in a directory you own. Interrupt
`serve` to shut it down and remove the socket. After restarting it, run
`cargo run --locked -- open "$demo/demo.ave.json"` to activate the saved project.
Restart the backend when updating AVE so that Rune, the CLI, and the daemon use
the same API version.

Each backend activates one project at a time. Clips keep absolute references to
their source files. Source ranges and timeline placement use integer
milliseconds. Track and clip IDs are stable. Track order is bottom to top in
the API. A video track contributes image and audio. An audio track contributes
audio only. Clips may overlap across tracks, and clips on the same track must
occupy disjoint half-open intervals.

Version 1 and 2 projects open on default video track 1. In ripple mode, append,
trim, and clip reorder keep that track contiguous. New tracks use positioned
mode. Explicit placement or a move puts the affected tracks in positioned mode,
where gaps remain and a trim keeps its timeline start. A move between tracks
keeps the clip's source range. Version 1 files use full-length source ranges.
Version 3 projects open with an empty title layer. Version 4 projects open with
no transitions. Version 5 projects open at 1280×720 and 30 fps. The next
successful edit writes version 6.

The backend saves each edit and undo before returning success. Undo history runs
for the active project session and clears on restart or project switch. An
`.ave-lock` sidecar coordinates exclusive access across backends and stays on
disk when the project is closed.

## Connect a CLI to an open AVE app

Use the CLI bundled inside the macOS app from any working directory. For an app
installed in Applications, run:

```sh
ave_cli="/Applications/AVE.app/Contents/MacOS/ave-backend"
"$ave_cli" sessions
"$ave_cli" --session SESSION_ID timeline
```

Replace `SESSION_ID` with the `id` beside the exact `project` path in the JSON
listing. Use the same flag for edits. Each open app publishes its own session
and the CLI requires an explicit ID, even with only one open app. The Cut
workspace picks up CLI edits automatically, usually within a second.

Published sessions use owner-only Unix sockets and records in
`~/.ave/sessions`. AVE removes its record on normal shutdown and ignores records
that no longer match a live backend and open project. Standalone servers can opt
in with `serve --discover` and a socket in a private directory. Existing
`--socket` and `AVE_SOCKET` workflows still work.

To package AVE for a saved project on macOS, use a new output app path in an
existing directory:

```sh
mkdir -p target/packages
packaging/macos/package.sh "/absolute/path/to/project.ave.json" target/packages/AVE.app
```

The package uses that project file in place. Use the packaged app's own path
in the CLI command if it is outside Applications.

## Local API

Send one JSON-RPC 2.0 request or batch followed by a newline per connection.
Responses are newline-delimited JSON. The request frame limit is 64 KiB.

| Method | Named parameters |
| --- | --- |
| `session.info` | None. Returns the backend ID, active project path, and revision |
| `project.create` | `path`, an absolute path for a new project file |
| `project.open` | `path`, an absolute path to a saved project file |
| `project.settings` | None |
| `project.setSettings` | `settings` with selected `width`, `height`, `fps`, optional `expected_revision` |
| `timeline.addClip` | `path`, an absolute path to local source media |
| `timeline.placeClip` | `path`, `track_id`, `start_ms`, optional `expected_revision` |
| `timeline.moveClip` | `clip_id`, `track_id`, `start_ms`, optional `expected_revision` |
| `track.add` | `kind` (`video` or `audio`), optional `expected_revision` |
| `track.reorder` | `track_id`, `to_index`, optional `expected_revision` |
| `title.add` | `title` (title fields), optional `expected_revision` |
| `title.edit` | `title_id`, `changes` (fields to replace), optional `expected_revision` |
| `title.remove` | `title_id`, optional `expected_revision` |
| `transition.add` | `transition` (kind and clip binding), `duration_ms`, optional `expected_revision` |
| `transition.resize` | `transition_id`, `duration_ms`, optional `expected_revision` |
| `transition.remove` | `transition_id`, optional `expected_revision` |
| `timeline.inspect` | None |
| `timeline.snapshot` | None |
| `timeline.trim` | `clip_id`, `source_in_ms`, `source_out_ms`, optional `expected_revision` |
| `timeline.reorder` | `clip_id`, `to_index`, optional `expected_revision` |
| `timeline.undo` | Optional `expected_revision` |
| `render.preview` | Optional `expected_revision` |
| `render.export` | `path`, an absolute path for a new MP4, optional `settings` overrides and `expected_revision` |
| `render.status` | `job_id` |
| `render.cancel` | `job_id` |

Creating, opening, appending, and inspecting return the project directly.
`timeline.snapshot` and the other edit methods return `{ project, revision }`.
The CLI prints the project as JSON. Rune sends the revision it displayed with
each edit. Agents can do the same from a snapshot to avoid applying an edit to
a changed timeline or another project.

Title fields are `text`, `start_ms`, `duration_ms`, `x_percent`, `y_percent`,
`alignment` (`left`, `center`, or `right`), `size_px`, `weight` (`regular` or
`semibold`), `color` (`{r,g,b}`), and `background` (`"transparent"` or
`{"solid":{"r":24,"g":34,"b":56}}`). Omitted fields in `changes` retain their
previous values.

To add a dissolve, pass a `transition` object with `kind` set to
`cross_dissolve` and the `from_clip_id` and `to_clip_id`. For a clip-edge fade,
use `fade_in` or `fade_out` and pass `clip_id`.

Project errors use `-32001` for no active project, `-32002` for project file or
timeline errors, `-32003` for media or FFprobe errors, `-32004` for an invalid
edit or empty undo history, and `-32005` for a stale revision.

Render methods return a job with `id`, `kind`, `state`, `revision`, and the
resolved `settings`. The
`output` field is set on success and `error` contains diagnostics on failure.
`-32006` indicates that a job could not start or be found. `-32007` indicates
that the backend did not match the explicitly requested session ID.

`cargo test --locked` runs the backend and CLI tests with a generated video fixture
and temporary Unix sockets. The backend and CLI build independently of Rune.
