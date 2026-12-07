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

Open the Rune Cut workspace on the same socket. Use Cmd/Ctrl+N for a new project, Cmd/Ctrl+O to open one, or Cmd/Ctrl+Shift+S to save a copy. The welcome screen also offers recent projects and manual project paths. A new empty project offers Add media in the viewer. Add video and audio tracks from
the timeline toolbar, change stacking order in the inspector’s **Tracks** tab,
or select a clip on the timeline to trim it and set its track and start. Use
the inspector’s **Clips** tab to select clips by name and start time.
The **Undo** and **Redo** buttons reverse and reapply changes from either client.
When a timeline/control has focus, Cmd/Ctrl+Z undoes and Cmd/Ctrl+Shift+Z
redoes. Focus a clip to use Delete/Backspace to remove it or S to split;
Left and Right step one output frame with a clip, ruler, or viewer focused.
Space toggles rendered preview playback while the timeline or playable viewer has focus. Text editing and file dialogs retain their own keyboard behavior. Rune picks up
CLI edits automatically, keeping selection and playhead within the same document. Open **Inspector → Activity → Refresh timeline** to request an immediate update. A connection error puts the same action in the status bar.

```sh
cargo run --locked --manifest-path frontend/Cargo.toml
```

Drag the body of a clip horizontally to move it on its track, with a
frame-snapped local preview. Overlaps and invalid transitions are rejected;
use the inspector to move between tracks. A successful move puts the track
in positioned mode; other clips do not ripple.
Drag either highlighted clip edge on the timeline to shorten or extend it.
The preview is local until release; a successful drag commits one edit that
Undo can reverse. Edge dragging snaps to output frames, stops at available
source media or an adjacent clip, and keeps all other clips fixed. A changed
edge explicitly puts that track in positioned (no-ripple) mode. Existing
transitions must remain valid, and concurrent timeline edits cancel the drag.
Use the timeline zoom controls (Fit through 32×) to expose short clip edges;
zoom centers on the playhead or selected clip. The clip inspector also has **Start to playhead** and **End to playhead**
for the same no-ripple edge operation without dragging. For very narrow clips, use the numeric inspector or `trim-edge CLIP start|end TIME_MS`.

The editor asynchronously extracts representative source frames for video clips
and staged import rows. These are read-only stills, not rendered timeline
frames. Before rendering, the viewer labels an available source still clearly;
if a render completes but native playback is unavailable, it displays a
frame from the rendered file at the current playhead, including the final
rendered frame when the playhead reaches the end. Frame stepping and scrubbing
continue to work; a new still appears after its asynchronous frame request
completes.

### Audio editing

Audio and video clips share the same trim and placement operations. On an audio
track, drag the horizontal gain line vertically to change linear clip gain from
0% to 200%; the footer shows the value and release commits one undoable edit.
Choose **Audio** in the clip inspector to type an exact gain percentage, adjust it in 10% steps, reset to 100%, or mute the clip. Return applies a typed value and Escape restores the saved value. Audio-track clips open with these controls visible until you choose a different inspector mode.
Use the **M** control beside a track name to mute its entire audio contribution
without hiding video or removing any clips. Muting preserves the prior gain.
Audio-track clips have fade-in/out shortcuts in the clip inspector, and the
transition inspector can resize or remove these fades.

Waveforms show source audio peaks (before gain, mute, and transitions), fetched
asynchronously from the backend for the selected source range. Clips without
audio have no waveform. Analysis is bounded to ten-minute selected ranges,
128 displayed source bins, and 128 cached entries; very long or unavailable
sources may show no waveform. Preview and export use the same backend gain,
mute, and fade processing.

```sh
cargo run --locked -- set-clip-audio 1 --gain-percent 75 --muted false
cargo run --locked -- set-track-mute 1 true
cargo run --locked -- undo
```

Use **Add media…** to open the staging sheet. Select a named destination track independently of clip selection, or drop files directly on a video/audio track to stage them for that destination. Browse files supports multi-selection; Browse folder scans only top-level regular local files. Review the validated queue, remove invalid entries or recheck, then Append. Files are not copied or moved. The backend appends up to 16 unique local media files in queue order in one atomic, revision-checked edit; one Undo removes the group. Audio tracks require an audio stream. Audio-only media on a video track requires explicit confirmation in Rune.
The Used sources tab lists unique files referenced by current timeline clips and stages them for reuse; it is not a separate media library. Folder review reports skipped entries and caps scanning at 256 entries and 64 candidates. Preparation and commit probes are time-bounded. The CLI equivalent is `append-clips TRACK_ID FILE...` or the compatible single-file `append-clip MEDIA TRACK_ID`. `inspect-media FILE` reads local media metadata without editing.
If media has
moved, select its clip and use **Relink media…** (CLI: `relink-clip CLIP MEDIA`).
The replacement must cover the existing source range and transition handles.
Placement, trim, and clip ID are preserved, and Undo restores the old reference.
**Remove clip** (CLI: `remove-clip CLIP`) removes the timeline reference and
its attached transitions, never the source file. Ripple tracks close the gap;
positioned tracks retain all other placements. Undo restores the entire edit.
**Split at playhead** cuts the selected clip at the closest output frame
(CLI: `split-clip CLIP TIME_MS` for an exact timeline millisecond). The left
segment retains its ID; outgoing transitions follow the new right segment.
Splits that would invalidate a transition are rejected.

Use **Remove** in the Tracks inspector (CLI: `remove-track ID`) to remove
an empty non-primary track. Populated tracks and track 1 cannot be removed.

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

Open **Titles** in Rune to add, edit, or remove a title. Click a title block
in the timeline to select it directly. The CLI exposes the same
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
remove it. Resolved transition windows are visible below clips on their tracks;
select a marker to open its inspector. The CLI supports the same operations. For example, clips 1 and 2 must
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

In Rune, select **Export** above the viewer to export an MP4 using project
settings, track its status, or cancel it. Exports continue from their original
snapshot even if you switch projects or edit the timeline. Keep AVE running
until completion and choose a new file for each export. After completion, **Show in Finder** (macOS) or **Show in folder** (Linux) reveals the exported MP4.

In Rune, select **Render preview** above the viewer. Use the centered **Play/Pause** icon once the preview is ready; its accessible action name and tooltip change with playback state. Drag the timeline ruler to scrub, or use the previous/next frame controls
to pause and step on the project frame grid. Native
playback is available on macOS with the pinned Rune version. If embedded playback is unavailable, **Open in player** opens the finished render in the default desktop media player. The rendered MP4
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

Both commands print job status as JSON. The optional `progress_percent`
is real encoded timeline progress (0–99 during rendering, 100 only after
successful publication); it is null until FFmpeg reports a timestamp. With `--wait`, AVE prints the job ID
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

Use `cargo run --locked -- save-as /absolute/path/to/copy.ave.json` to
save the active project to a new file and switch to the copy. The original
file and source media stay in place. Existing destinations are never
overwritten, and the copy starts a fresh undo history. A failed Save As
leaves the active project unchanged.

In the Rune workspace, select **Project** to see the current project path
and use **New…**, **Open…**, or **Save As…** for native file selection.
The explicit absolute-path controls remain available if a file picker is unavailable. A project
switch resets the local inspector and invalidates the old preview. The Project
panel remembers up to 12 recently opened project paths in private user preferences
under `~/.ave`, separate from the project files.

**Close project** (CLI: `close`) releases the document lock and editing history
without quitting AVE or touching saved files. Existing exports continue.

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
successful edit writes version 7. Version 1–6 projects default to 100% clip gain and unmuted clips/tracks.

The backend saves each edit and undo before returning success. Undo and redo history run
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

Sessions without an open document return `project: null`; select their ID
explicitly to create or open a project. Published sessions use owner-only Unix sockets and records in
`~/.ave/sessions`. AVE removes its record on normal shutdown and ignores records
that no longer match a live backend. Standalone servers can opt
in with `serve --discover` and a socket in a private directory. Existing
`--socket` and `AVE_SOCKET` workflows still work.

To package a general AVE app on macOS, use a new output app path in an
existing directory:

```sh
mkdir -p target/packages
packaging/macos/package.sh target/packages/AVE.app
```

The app starts without an open project. To optionally open a saved project
at startup, use the existing two-argument packaging form:
`packaging/macos/package.sh /absolute/path/to/project.ave.json target/packages/AVE.app`.
The optional startup project is used in place, never copied or moved.
Use the packaged app's own path in the CLI command if it is outside Applications.

### Try a pull request build

The **PR checks and builds** workflow runs the backend and Rune tests on macOS
arm64. When the checks pass, the preview archive is available in the workflow
run's **Artifacts** section. Same-repository PRs also get a comment with the
download link.

Extract `ave-macos-arm64.zip` and open the included `AVE.app`. It is an
ad-hoc-signed test build. Install FFmpeg with `libx264` and `ffprobe` on
the test Mac.

## Local API

Send one JSON-RPC 2.0 request or batch followed by a newline per connection.
Responses are newline-delimited JSON. The request frame limit is 64 KiB.

| Method | Named parameters |
| --- | --- |
| `session.info` | None. Returns the backend ID, active project path, and revision |
| `project.create` | `path`, an absolute path for a new project file |
| `project.open` | `path`, an absolute path to a saved project file |
| `project.createSnapshot`, `project.openSnapshot` | Absolute `path`, optional `expected_revision`; return a snapshot |
| `project.close` | Optional `expected_revision`; returns session information with no active project |
| `project.saveAs` | `path`, an absolute path to a new project file, optional `expected_revision` |
| `project.settings` | None |
| `project.setSettings` | `settings` with selected `width`, `height`, `fps`, optional `expected_revision` |
| `timeline.relinkClip` | `clip_id`, absolute `path`, optional `expected_revision` |
| `timeline.appendClip` | Absolute `path`, `track_id`, optional `expected_revision` |
| `timeline.addClip` | `path`, an absolute path to local source media |
| `timeline.placeClip` | `path`, `track_id`, `start_ms`, optional `expected_revision` |
| `timeline.moveClip` | `clip_id`, `track_id`, `start_ms`, optional `expected_revision` |
| `track.add` | `kind` (`video` or `audio`), optional `expected_revision` |
| `track.remove` | `track_id`, optional `expected_revision` (empty, non-primary track) |
| `track.reorder` | `track_id`, `to_index`, optional `expected_revision` |
| `title.add` | `title` (title fields), optional `expected_revision` |
| `title.edit` | `title_id`, `changes` (fields to replace), optional `expected_revision` |
| `title.remove` | `title_id`, optional `expected_revision` |
| `transition.add` | `transition` (kind and clip binding), `duration_ms`, optional `expected_revision` |
| `transition.resize` | `transition_id`, `duration_ms`, optional `expected_revision` |
| `transition.remove` | `transition_id`, optional `expected_revision` |
| `timeline.inspect` | None |
| `timeline.snapshot` | None |
| `timeline.splitClip` | `clip_id`, timeline `time_ms`, optional `expected_revision` |
| `timeline.removeClip` | `clip_id`, optional `expected_revision` |
| `timeline.trimEdge` | `clip_id`, `edge` (`start` or `end`), timeline `time_ms`, optional `expected_revision` |
| `timeline.trim` | `clip_id`, `source_in_ms`, `source_out_ms`, optional `expected_revision` |
| `timeline.reorder` | `clip_id`, `to_index`, optional `expected_revision` |
| `timeline.undo` | Optional `expected_revision` |
| `timeline.redo` | Optional `expected_revision` |
| `render.preview` | Optional `expected_revision` |
| `render.export` | `path`, an absolute path for a new MP4, optional `settings` overrides and `expected_revision` |
| `render.status` | `job_id` |
| `render.cancel` | `job_id` |

Creating, opening, appending, and inspecting return the project directly.
`timeline.snapshot` and the other edit methods return `{ project, path, document_id, revision, can_undo, can_redo }`.
`document_id` stays stable during edits but changes when a document is activated
or replaced, even when a client switches away and back before a GUI refresh.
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
resolved `settings`, and optional `progress_percent`. The
`output` field is set on success and `error` contains diagnostics on failure.
`-32006` indicates that a job could not start or be found. `-32007` indicates
that the backend did not match the explicitly requested session ID.

`cargo test --locked` runs the backend and CLI tests with a generated video fixture
and temporary Unix sockets. The backend and CLI build independently of Rune.
