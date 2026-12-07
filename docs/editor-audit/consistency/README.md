# Native editor consistency audit

The comparison starts at `9844b22`, the merged AVE main branch. Both versions ran against generated local media. The screenshots below come from the AVE executable and Rune renderer with the same fixture, viewport and scripted inputs.

| Workflow | Before | After |
| --- | --- | --- |
| Timeline and clip timing | **Add media…** and **To Video 1 ▾** both opened the same sheet. The second button left the destination list closed. Apply trim was enabled with unchanged values. [Before](timeline-before.png) | **Add media to Video 1…** opens the sheet once. The named track picker also handles clip placement. Unchanged trim and placement actions are disabled. [After](timeline-after.png) |
| Import | The sheet had two dismissal buttons. [Before](import-before.png) | Cancel and Escape dismiss the sheet. The destination, file queue, native picker and direct drops remain available. [After](import-after.png) |
| Export | The file picker and manual path form competed for space, and “Choose destination…” gave no indication that confirming the picker starts the job. [Before](export-before.png) | **Export…** starts the picker workflow. Manual entry lives under the same disclosure used for project paths and opens automatically on picker failure. [After](export-after.png) |
| Titles at 620 × 480 | Adding a title required scrolling past its position, color and style controls. [Before](title-before.png) | Add, Save and Remove stay visible while the fields scroll. New title starts a draft at the playhead. [After](title-after.png) |

## Design decisions

- Track creation already had one direct action per type. Video and audio create different track kinds. Keeping both takes one click. A track header, a file dropped on a lane and the empty viewer each provide destination or first-use context.
- The compact navigation now calls the transition editor **Transitions**, matching the full-width header. Refresh lives with Activity during normal synchronization. Connection recovery exposes Refresh timeline in the status bar.
- New, Open and Save As use the platform command modifier. Linux buttons also respond to Return. File pickers, text editing, timeline frame stepping and clip commands retain their own keyboard scopes.
- Settings validates the draft with the backend’s dimensions and frame-rate rules. Invalid values display the specific constraint while the saved project stays available. Apply settings and Revert distinguish a draft from a committed edit.

Final Cut Pro’s selected-clip audio inspector informed the placement of gain controls. Premiere’s contextual keyboard commands informed focus handling. Apple’s window and keyboard guidance informed the compact layout. [Final Cut Pro audio controls](https://support.apple.com/guide/final-cut-pro/verc1fabb77/mac) · [Premiere shortcuts](https://helpx.adobe.com/premiere/desktop/get-started/keyboard-shortcuts/default-keyboard-shortcuts.html) · [Apple design guidance](https://developer.apple.com/design/human-interface-guidelines/designing-for-macos/)

## Workflow verification

| Area | Observed result |
| --- | --- |
| Welcome and Project | New and Open request their respective native dialogs on arrival. Cancelling leaves the project untouched. Save As through the keyboard produced a second file whose timeline matched the original, the CLI, and the raw JSON-RPC snapshot. On the Linux desktop, an unavailable file portal exposed the editable path in the Project panel. |
| Timeline and inspector | In a visible Linux window, adding an audio track and choosing its header changed the destination shown on the media button. Reusing a source and appending created clip 2 on audio track 2. The saved file, CLI and JSON-RPC agreed. The Clips, Tracks and Activity views remain available through Inspector. Left and Right moved the playhead one frame in Rune runs at 620 × 480 and 1200 × 760. |
| Concurrent import | With an audio destination selected, a second client removed that track. The open sheet flagged the timeline change. After cancelling, Add media reopened on Video 1. The CLI and raw snapshot agreed on the remaining track. A separate staged-file check verified that Review latest kept the queue when another client appended a clip. |
| Clip audio | Typed 73% and pressed Return in the running editor. The CLI and JSON-RPC agreed on the saved gain. Escape restored the saved value after invalid input in the Rune interaction test. [Compact audio inspector](clip-gain.png) |
| Titles | At 620 × 480, scrolled to Background, chose Transparent and saved an existing title. Added a second title at the same size and verified both through the CLI. A separate GUI title add produced identical CLI and JSON-RPC snapshots. |
| Transitions | On a project with more than 48 clips, selected clip 50 by name on page two and added a 400 ms fade. The CLI and raw snapshot agreed on the target and duration. Save duration was disabled until the value changed. [Transition inspector](transition-page-two.png) |
| Settings | Entering 27 fps displayed the supported rates before submission. Applying the 1080p60 preset changed the saved project to 1920 × 1080 at 60 fps. The CLI and JSON-RPC returned the same settings. |
| Preview and export | The Linux preview displayed the rendered frame. The baseline GUI, updated GUI, and CLI exported the same eight-second fixture to byte-identical MP4s. FFprobe reported H.264 video at 1280 × 720 and 30 fps plus stereo AAC at 48 kHz. A separate three-second GUI export reported completion with the same job ID, settings, and destination through the CLI and raw JSON-RPC. |

## Final consistency check

An independent reviewer revisited the workspace at 620 × 480 and 1280 × 800 and exercised staged import after an external edit. Follow-up reviews caught a clipped gain step and a timing field partly hidden by the title footer. On the final build, the gain row and transition duration fit at minimum width. The title timing fields fit both blank and selected states, and scrolling exposes style controls while Save and Remove stay visible. The locked suites passed all 35 frontend and 71 backend tests.

The visible-window checks used the Linux desktop. Scripted picker responses exercised successful native dialog callbacks in Rune. Linux embedded playback uses AVE’s existing rendered-frame fallback. The macOS picker, embedded playback, VoiceOver and physical audio output still need a Mac acceptance pass.
