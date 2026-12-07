# AVE editing workflow audit

This pass follows a cut from another client assembling footage through a human trimming it, adjusting audio, reviewing frames, and exporting an MP4. The starting point was `97099cb`. All media in the captures came from generated local fixtures.

## Design and screen review

The initial capture covered Welcome, Project, Import, Preview, the timeline, all four clip-inspector tabs, Titles, Transitions, Settings and Export. The compact workspace lost its available video still. In the expanded inspector, video-clip gain was below placement and ripple controls. When another client appended footage, Activity reported synchronization without telling the editor what changed.

The design study kept the viewer and timeline in place and moved frequent clip controls to the top of the existing inspector. The implemented design uses two pinned selectors, so that switching between timing and audio takes one click even after scrolling. Clip selection, drafts and undo continue to use the existing project model.

[Compact workspace before changes](compact-before.png) · [Inspector and transport design study](inspector-study.svg) · [Audio inspector at 620 × 480](audio-at-minimum-size.png) · [Activity after an external append](external-assembly.png)

The comparisons used Premiere’s frame-step keyboard commands, Final Cut Pro’s contextual audio inspector, and Apple’s guidance on window resizing and keyboard interaction. AVE retains its own timeline model and Rune components.

[Adobe keyboard shortcuts](https://helpx.adobe.com/premiere/desktop/get-started/keyboard-shortcuts/default-keyboard-shortcuts.html) · [Final Cut Pro audio inspector](https://support.apple.com/guide/final-cut-pro/verc1fabb77/mac) · [Apple’s macOS design guidance](https://developer.apple.com/design/human-interface-guidelines/designing-for-macos/)

## Workflow results

| Screen or workflow | Observed behavior |
| --- | --- |
| Welcome and Project | Created, opened, saved a copy and reopened both documents through the CLI. Rune tests exercised picker cancellation, manual path access and the welcome layout at minimum width. |
| Import | Used the Rune Browse files control and a scripted picker response. The selected MP4 appeared as Ready before append. The saved project contained the eight-second clip. Regression tests covered stale revisions, invalid media, drop destinations and atomic batch undo. |
| Agent edits and Activity | A second CLI client appended a clip while the editor remained open. The Activity row read “Another client · 1 clip added”. The summary compares stable IDs across snapshots and represents the net change between observations. Tests covered preserving the playhead, selection and unrelated drafts. |
| Timeline, clip list and tracks | Opened the list and track-order views. Dragging a video end handle changed the saved duration from 6,000 to 5,467 ms. Clicking Undo restored 6,000 ms and Redo reapplied 5,467 ms. Runtime tests exercised zoom, collision rejection, gesture cancellation and marker selection. |
| Playback and scrubbing | Stepped right from the focused viewer, clip and ruler. At 30 fps each advanced one frame. The text input retained caret navigation. On Linux, where pinned Rune playback is unavailable, a successful render supplied the frame at the playhead. At 34 ms the frame seek used 33 ms; FFmpeg returned the intended second frame. At the six-second endpoint, 5,966 ms decoded the final frame. |
| Audio | Audio tracks opened with gain, mute and fades available. Video clips offered the same Audio selector. A Rune click raised clip gain from 100% to 110%; mute, Undo and Redo were confirmed in the saved backend state. The CLI round trip separately verified 150% gain and track mute. Sample-level integration tests covered fades, mixing, clipping and mute. |
| Titles and transitions | Entered “First cut review” in the Titles inspector and saved a two-second overlay. Added a 400 ms fade-in to clip 1 through transition selection. Read both edits from the backend and reversed them with Undo. |
| Settings | Applied the 1080p60 preset in the inspector. The saved project reported 1920 × 1080 at 60 fps. Undo returned it to its prior settings. |
| Export | Chose a destination through Rune. The panel reported completion and the saved path. ffprobe verified eight-second H.264 video and AAC stereo audio at 1280 × 720. A second export from the CLI produced matching six-second stream durations for a trimmed two-track cut. Existing tests cover destination collisions, cancellation and job snapshots. |

The rendered-preview transport exposes **Open in player** when embedded playback is unavailable. A successful export offers **Show in Finder** on macOS or **Show in folder** on Linux. Rune recorded the file-manager request for the completed job’s MP4. Runtime tests check repeat activation and the path used when the destination draft changes.

[Rendered-preview transport](rendered-preview.png) · [Completed export](completed-export.png)

## Verification boundaries

The screenshots were produced by the actual Rune application on Linux with software rendering. Scripts issued pointer, keyboard and picker events to the same controls used in the desktop window. The application was connected to a real backend over a private Unix socket. Timing and output checks read the saved project, decoded frames or probed the finished file. The desktop tests use synthetic picker responses; native panel presentation, VoiceOver narration and physical macOS audio output need a Mac acceptance pass. Software-renderer frame timings do not measure production GPU performance.

The final Linux run passed 71 backend and 29 frontend tests. A second staged import with row removal and repeated inspector switches retained the correct source and backend values. At 620 × 480, clip gain and both inspector selectors remained reachable, and the viewer retained its video image. Lower controls still require scrolling. A light-mode capture also settled with no Rune tree warnings. The preview renders a snapshot on demand; exporting a snapshot does not implicitly start a separate preview job.
