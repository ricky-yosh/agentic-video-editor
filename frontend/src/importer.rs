//! App-owned media staging. Native pickers only choose paths; the backend owns
//! validation and the one revision-checked mutation.
use crate::{State, button, message};
use ave::{
    model::{MAX_IMPORT_PATH_BYTES, MAX_IMPORT_PATHS, MediaInfo, TrackKind},
    rpc::{Client, TimelineEdit},
};
use rune::tok::{self, Theme, type_};
use rune::{Color, El, FileDialogOptions, Latest, ScrollSpec, Tx, Waker, col, el, row, text};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

static FOLDER_ICON: rune::Icon = rune::Icon {
    name: "ave-folder",
    view: 24.0,
    body: r#"<path d="M3 6 H10 L12 8 H21 V19 H3 Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>"#,
};
const MAX_CANDIDATES: usize = 64;
const MAX_FOLDER_ENTRIES: usize = 256;
const PREPARE_BUDGET: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    info: Option<MediaInfo>,
    issue: Option<String>,
    skipped: bool,
}
struct Prepared {
    revision: String,
    rows: Vec<Entry>,
    note: Option<String>,
}
#[derive(Default)]
pub(super) struct Importer {
    pub(super) target: u64,
    pub(super) open: bool,
    pub(super) committing: bool,
    pub(super) hover_track: Option<u64>,
    pub(super) hover_count: Option<usize>,
    pending_paths: Vec<PathBuf>,
    hover_zone: bool,
    revision: String,
    rows: Vec<Entry>,
    checking: bool,
    request: Latest<Prepared>,
    cancel: Option<Arc<AtomicBool>>,
    note: Option<String>,
    sources: bool,
    choosing_target: bool,
    allow_audio_only: bool,
    uncertain: bool,
}
impl Importer {
    pub(super) fn set_waker(&mut self, waker: Waker) {
        self.request.set_waker(waker);
    }
    pub(super) fn target(&self) -> u64 {
        if self.target == 0 { 1 } else { self.target }
    }
    pub(super) fn reset(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.request.cancel();
        self.open = false;
        self.committing = false;
        self.checking = false;
        self.hover_track = None;
        self.hover_count = None;
        self.pending_paths.clear();
        self.hover_zone = false;
        self.rows.clear();
        self.note = None;
        self.sources = false;
        self.choosing_target = false;
        self.allow_audio_only = false;
        self.uncertain = false;
    }
    pub(super) fn sync_target(&mut self, project: &ave::model::Project) {
        if !self.open && !project.tracks.iter().any(|t| t.id == self.target()) {
            self.target = 1;
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        let Some(prepared) = self.request.take() else {
            return false;
        };
        self.checking = false;
        self.pending_paths.clear();
        self.cancel = None;
        if !self.open || self.revision != prepared.revision {
            return true;
        }
        let mut known: HashSet<_> = self.rows.iter().map(|r| r.path.clone()).collect();
        for r in prepared.rows {
            if known.insert(r.path.clone()) && self.rows.len() < MAX_CANDIDATES {
                self.rows.push(r);
            }
        }
        self.note = prepared.note;
        self.allow_audio_only = false;
        true
    }
    pub(super) fn set_commit_error(&mut self, message: String, uncertain: bool) {
        self.uncertain = uncertain;
        self.note = Some(if uncertain {
            format!("{message} Close this sheet and inspect the timeline before staging again.")
        } else {
            message
        });
    }
    pub(super) fn thumbnail_keys(&self) -> Vec<crate::thumbnails::Key> {
        self.rows
            .iter()
            .filter_map(|r| {
                r.info
                    .as_ref()
                    .filter(|i| i.has_video)
                    .map(crate::thumbnails::Key::staged)
            })
            .collect()
    }
    pub(super) fn settled(&self) -> bool {
        !self.checking
    }
}
pub(super) fn track_name(state: &State, id: u64) -> String {
    state
        .snapshot
        .as_ref()
        .and_then(|s| s.project.tracks.iter().find(|t| t.id == id))
        .map_or_else(
            || format!("Track {id}"),
            |t| {
                format!(
                    "{} {}",
                    if t.kind == TrackKind::Video {
                        "Video"
                    } else {
                        "Audio"
                    },
                    id
                )
            },
        )
}
fn entry_error(path: PathBuf, issue: String, skipped: bool) -> Entry {
    Entry {
        path,
        info: None,
        issue: Some(issue),
        skipped,
    }
}
fn filename(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
fn source_kind(info: &MediaInfo) -> &'static str {
    match (info.has_video, info.has_audio) {
        (true, true) => "Video + audio",
        (true, false) => "Video",
        _ => "Audio",
    }
}
fn prepare(
    client: Client,
    revision: String,
    inputs: Vec<PathBuf>,
    remaining: usize,
    cancel: Arc<AtomicBool>,
) -> Prepared {
    let started = Instant::now();
    let mut candidates = Vec::new();
    let mut note = None;
    let mut inspected = 0;
    let mut omitted = 0;
    let mut stale = false;
    for path in inputs.into_iter().take(MAX_CANDIDATES + 1) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if candidates.len() >= remaining {
            note = Some(format!(
                "Candidate limit reached ({MAX_CANDIDATES}). Choose fewer files."
            ));
            break;
        }
        if path.is_absolute() && path.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(entries) => {
                    let mut discovered = Vec::new();
                    for item in entries {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        inspected += 1;
                        if inspected > MAX_FOLDER_ENTRIES || started.elapsed() >= PREPARE_BUDGET {
                            note = Some(format!(
                                "Folder limit reached ({MAX_FOLDER_ENTRIES} entries). Choose fewer files."
                            ));
                            break;
                        }
                        match item {
                            Ok(e) => {
                                let p = e.path();
                                let ty = e.file_type();
                                if ty.as_ref().is_ok_and(|t| t.is_file())
                                    && !filename(&p).starts_with('.')
                                {
                                    discovered.push(p);
                                } else {
                                    omitted += 1;
                                }
                            }
                            Err(e) => {
                                note = Some(format!("Could not read folder entry: {e}"));
                                break;
                            }
                        }
                    }
                    discovered.sort();
                    for p in discovered {
                        if candidates.len() >= remaining {
                            note = Some(format!(
                                "Candidate limit reached ({MAX_CANDIDATES}). Choose fewer files."
                            ));
                            break;
                        }
                        candidates.push((p, true));
                    }
                }
                Err(_) => candidates.push((path, false)), // backend supplies useful validation detail
            }
        } else {
            candidates.push((path, false));
        }
    }
    if omitted > 0 {
        note = Some(format!(
            "{}{} folder entries skipped (hidden, subfolder, symlink or not a regular file).",
            note.map_or(String::new(), |n| format!("{n} ")),
            omitted
        ));
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for (path, folder) in candidates {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !seen.insert(path.clone()) {
            continue;
        }
        if stale || started.elapsed() >= PREPARE_BUDGET {
            rows.push(entry_error(
                path,
                if stale {
                    "Timeline changed; review latest revision.".into()
                } else {
                    "Checking time limit reached; remove or retry.".into()
                },
                false,
            ));
            continue;
        }
        match client.inspect_media_with_timeout(
            &path,
            Some(&revision),
            PREPARE_BUDGET.saturating_sub(started.elapsed()),
        ) {
            Ok(info) => rows.push(Entry {
                path: info.path.clone(),
                info: Some(info),
                issue: None,
                skipped: false,
            }),
            Err(e) => {
                stale = matches!(&e, ave::rpc::ClientError::Server { code: -32005, .. });
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let skipped = folder
                    && matches!(&e, ave::rpc::ClientError::Server { code: -32003, .. })
                    && matches!(
                        ext.as_str(),
                        "txt"
                            | "json"
                            | "md"
                            | "csv"
                            | "pdf"
                            | "xml"
                            | "srt"
                            | "jpg"
                            | "jpeg"
                            | "png"
                    );
                let issue = match e {
                    ave::rpc::ClientError::Server { message, .. } => message,
                    other => other.to_string(),
                };
                rows.push(entry_error(path, issue, skipped && !stale));
            }
        }
    }
    Prepared {
        revision,
        rows,
        note,
    }
}
impl State {
    pub(super) fn import_allowed(&self) -> bool {
        self.snapshot.is_some()
            && !self.busy
            && !self.refresh_required
            && !self.media_dialog_open
            && !self.document_dialog_open
            && !self.export.choosing()
            && !self.importer.committing
            && !self.importer.uncertain
    }
    pub(super) fn set_import_target(&mut self, id: u64) {
        if self.import_allowed()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.project.tracks.iter().any(|t| t.id == id))
        {
            self.importer.target = id;
            self.importer.allow_audio_only = false;
            self.importer.choosing_target = false;
        }
    }
    pub(super) fn open_import(&mut self, id: u64) {
        if !self.import_allowed() {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if !snapshot.project.tracks.iter().any(|t| t.id == id) {
            return;
        }
        let revision = snapshot.revision.clone();
        self.importer.reset();
        self.importer.target = id;
        self.importer.revision = revision;
        self.importer.open = true;
        self.preview.pause();
    }
    pub(super) fn cancel_import(&mut self) {
        if !self.importer.committing && !self.media_dialog_open {
            self.importer.reset();
            if let Some(snapshot) = &self.snapshot {
                self.importer.sync_target(&snapshot.project);
            }
        }
    }
    pub(super) fn stage_drop(&mut self, id: u64, paths: &[PathBuf]) {
        if !self.import_allowed() || self.importer.open {
            return;
        }
        self.open_import(id);
        self.stage_paths(paths.to_vec());
    }
    fn stage_paths(&mut self, paths: Vec<PathBuf>) {
        if !self.import_allowed() || !self.importer.open || self.importer.checking {
            return;
        }
        if !self.import_current() {
            self.importer.note =
                Some("Timeline changed. Review against the latest revision before adding.".into());
            return;
        }
        if paths.is_empty() {
            return;
        }
        if paths.len() > MAX_CANDIDATES.saturating_sub(self.importer.rows.len()) {
            self.importer.note = Some(format!("Choose at most {MAX_CANDIDATES} candidate paths."));
            return;
        }
        self.importer.checking = true;
        self.importer.pending_paths = paths.clone();
        self.importer.sources = false;
        self.importer.note = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.importer.cancel = Some(cancel.clone());
        let work = (
            self.client.clone(),
            self.importer.revision.clone(),
            paths,
            MAX_CANDIDATES - self.importer.rows.len(),
            cancel,
        );
        self.importer
            .request
            .request(work, |(c, r, p, n, cancel)| prepare(c, r, p, n, cancel));
    }
    fn import_current(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| {
            s.revision == self.importer.revision
                && s.project
                    .tracks
                    .iter()
                    .any(|t| t.id == self.importer.target())
        })
    }
    fn browse_import(&mut self, folder: bool, tx: &mut Tx) {
        if !self.import_allowed()
            || !self.importer.open
            || self.importer.checking
            || !self.import_current()
        {
            return;
        }
        self.media_dialog_open = true;
        let options = FileDialogOptions {
            title: if folder {
                "Choose media folder".into()
            } else {
                "Choose local media files".into()
            },
            directory: self
                .snapshot
                .as_ref()
                .and_then(|s| s.path.as_ref())
                .and_then(|p| p.parent())
                .map(Path::to_owned),
            ..Default::default()
        };
        let revision = self.importer.revision.clone();
        let answer = move |s: &mut State,
                           result: Result<Option<Vec<PathBuf>>, rune::FileDialogError>,
                           _: &mut Tx| {
            s.media_dialog_open = false;
            if !s.importer.open || s.importer.revision != revision || !s.import_current() {
                s.importer.note =
                    Some("Timeline changed while choosing files. Review again.".into());
                return;
            }
            match result {
                Ok(Some(paths)) => s.stage_paths(paths),
                Ok(None) => {}
                Err(e) => {
                    s.importer.note = Some(format!(
                        "System picker unavailable: {e}. Drop local files here or use AVE CLI append-clip."
                    ))
                }
            }
        };
        if folder {
            tx.open_folder(options, move |s, result, tx| {
                answer(s, result.map(|p| p.map(|p| vec![p])), tx)
            });
        } else {
            tx.open_files(options, answer);
        }
    }
    fn review_import(&mut self) {
        if !self.import_allowed() || self.importer.checking {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if !snapshot
            .project
            .tracks
            .iter()
            .any(|t| t.id == self.importer.target())
        {
            self.importer.note = Some("Choose an existing destination track.".into());
            return;
        }
        let paths = self
            .importer
            .rows
            .iter()
            .filter(|r| !r.skipped)
            .map(|r| r.path.clone())
            .collect();
        self.importer.rows.clear();
        self.importer.revision = snapshot.revision.clone();
        self.stage_paths(paths);
    }
    fn commit_import(&mut self) {
        if !can_commit(self) {
            return;
        }
        let paths = self
            .importer
            .rows
            .iter()
            .filter_map(|r| r.info.as_ref().map(|i| i.path.clone()))
            .collect::<Vec<_>>();
        self.importer.committing = true;
        self.submit(TimelineEdit::AppendClips {
            paths,
            track_id: self.importer.target(),
        });
    }
}
fn kind(state: &State) -> Option<TrackKind> {
    state
        .snapshot
        .as_ref()?
        .project
        .tracks
        .iter()
        .find(|t| t.id == state.importer.target())
        .map(|t| t.kind)
}
fn problem(state: &State, r: &Entry) -> Option<String> {
    if r.skipped {
        return None;
    }
    if let Some(issue) = &r.issue {
        return Some(issue.clone());
    }
    let info = r.info.as_ref()?;
    if kind(state) == Some(TrackKind::Audio) && !info.has_audio {
        return Some("No audio stream for this audio track.".into());
    }
    None
}
fn audio_only(state: &State) -> bool {
    kind(state) == Some(TrackKind::Video)
        && state
            .importer
            .rows
            .iter()
            .any(|r| r.info.as_ref().is_some_and(|i| !i.has_video))
}
fn counts(state: &State) -> (usize, usize, usize) {
    let ready = state
        .importer
        .rows
        .iter()
        .filter(|r| r.info.is_some() && problem(state, r).is_none())
        .count();
    let skipped = state.importer.rows.iter().filter(|r| r.skipped).count();
    (ready, skipped, state.importer.rows.len() - ready - skipped)
}
fn can_commit(state: &State) -> bool {
    let (ready, _, failed) = counts(state);
    let paths: Vec<_> = state
        .importer
        .rows
        .iter()
        .filter_map(|r| r.info.as_ref().map(|i| &i.path))
        .collect();
    state.import_allowed()
        && state.importer.open
        && state.import_current()
        && !state.importer.checking
        && ready > 0
        && ready <= MAX_IMPORT_PATHS
        && failed == 0
        && (!audio_only(state) || state.importer.allow_audio_only)
        && serde_json::to_vec(&paths).is_ok_and(|v| v.len() <= MAX_IMPORT_PATH_BYTES)
}
fn primary(key: &str, label: &str, disabled: bool, p: &Theme) -> El {
    let accent = crate::appearance::accent(p);
    if disabled {
        button(key, label, true, p).h(32.0)
    } else {
        crate::button_content(key, false, p)
            .h(32.0)
            .radius(6.0)
            .fill(accent)
            .hover_fill(accent.mix(p.text, 0.08))
            .press_fill(accent.mix(p.text, 0.14))
            .label(label)
            .child(
                text(label)
                    .font(type_::SECTION)
                    .color(crate::appearance::accent_ink(p))
                    .a11y_hidden(),
            )
    }
}
pub(super) fn add_button(key: &str, label: &str, disabled: bool, p: &Theme) -> El {
    primary(key, label, disabled, p)
}
pub(super) fn overlay(state: &State, width: f32, height: f32, p: &Theme) -> El {
    let imp = &state.importer;
    let blocked =
        state.busy || imp.committing || state.media_dialog_open || imp.checking || imp.uncertain;
    let current = state.import_current();
    let (ready, skipped, failed) = counts(state);
    let target_row = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(
            text("Destination")
                .font(type_::LABEL)
                .color(p.text_secondary),
        )
        .child(
            button(
                "import-target",
                &format!("{} ▾", track_name(state, imp.target())),
                blocked,
                p,
            )
            .h(32.0)
            .label("Choose import destination")
            .expanded(imp.choosing_target)
            .on_press(|s: &mut State| s.importer.choosing_target = !s.importer.choosing_target),
        )
        .child(
            text("Append in queue order")
                .font(type_::LABEL)
                .color(p.text_secondary)
                .truncate(),
        );
    let mut target = col().w_full().gap(4.0).child(target_row);
    if imp.choosing_target
        && let Some(snapshot) = &state.snapshot
    {
        let mut list = col()
            .gap(3.0)
            .w_full()
            .max_h(100.0)
            .scroll(ScrollSpec::default());
        for track in &snapshot.project.tracks {
            let id = track.id;
            list = list.child(
                button(
                    format!("import-target-{id}"),
                    &track_name(state, id),
                    blocked,
                    p,
                )
                .h(28.0)
                .checked(imp.target() == id)
                .on_press(move |s: &mut State| s.set_import_target(id)),
            );
        }
        target = target.child(list);
    }
    let tabs = row()
        .gap(5.0)
        .child(
            crate::section_button("staged-files", "Staged files", !imp.sources, blocked, p)
                .checked(!imp.sources)
                .on_press(|s: &mut State| s.importer.sources = false),
        )
        .child(
            crate::section_button("used-sources", "Used sources", imp.sources, blocked, p)
                .checked(imp.sources)
                .on_press(|s: &mut State| s.importer.sources = true),
        );
    let mut main = col()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .gap(6.0)
        .scroll(ScrollSpec::default());
    if imp.sources {
        main = main.child(message(
            "source-explanation",
            "Only files referenced by current timeline clips appear here.",
            p,
        ));
        let mut sources: BTreeMap<PathBuf, (u64, usize)> = BTreeMap::new();
        if let Some(s) = &state.snapshot {
            for c in &s.project.clips {
                let v = sources
                    .entry(c.path.clone())
                    .or_insert((c.media_duration_ms, 0));
                v.1 += 1;
            }
        }
        for (i, (path, (duration, uses))) in sources.into_iter().enumerate() {
            let name = filename(&path);
            main = main.child(
                row()
                    .key(format!("used-source-row-{:?}", path))
                    .w_full()
                    .items_center()
                    .padding(8.0)
                    .gap(8.0)
                    .radius(5.0)
                    .fill(p.control_track)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text(name.clone())
                                    .font(type_::SECTION)
                                    .color(p.text)
                                    .truncate(),
                            )
                            .child(
                                text(format!(
                                    "{:.3}s · {uses} clip{}",
                                    duration as f64 / 1000.0,
                                    if uses == 1 { "" } else { "s" }
                                ))
                                .font(type_::LABEL)
                                .color(p.text_secondary),
                            ),
                    )
                    .child(
                        button(format!("stage-source-{i}"), "Stage", blocked || !current, p)
                            .h(28.0)
                            .help(path.display().to_string())
                            .label(format!("Stage {name}"))
                            .on_press(move |s: &mut State| s.stage_paths(vec![path.clone()])),
                    ),
            );
        }
    } else {
        let empty = imp.rows.is_empty() && imp.pending_paths.is_empty();
        let heading = if state.media_dialog_open {
            "Choose local files in the system dialog…"
        } else if imp.checking {
            "Checking media…"
        } else if imp.hover_zone {
            "Release to stage files"
        } else if empty {
            "Drop video or audio files here"
        } else {
            "Drop more files"
        };
        let spacious = width >= 1400.0 && height >= 900.0;
        let browse = row()
            .key("import-browse-actions")
            .gap(8.0)
            .child(
                (if empty {
                    primary("browse-files", "Browse files…", blocked || !current, p)
                } else {
                    button("browse-files", "Browse files…", blocked || !current, p).h(32.0)
                })
                .on_press_tx(|s: &mut State, tx| s.browse_import(false, tx)),
            )
            .child(
                button("browse-folder", "Browse folder…", blocked || !current, p)
                    .h(32.0)
                    .on_press_tx(|s: &mut State, tx| s.browse_import(true, tx)),
            );
        let mut zone = if empty {
            let mut empty_zone = col()
                .h((height - 365.0).clamp(100.0, 152.0))
                .center()
                .gap(9.0);
            if height >= 560.0 {
                empty_zone = empty_zone.child(
                    rune::icon(&FOLDER_ICON, 25.0)
                        .color(p.text_secondary)
                        .a11y_hidden(),
                );
            }
            empty_zone
                .child(
                    text(heading)
                        .key("drop-heading")
                        .font(type_::TITLE)
                        .color(p.text),
                )
                .child(browse)
        } else {
            row()
                .h(48.0)
                .items_center()
                .gap(8.0)
                .child(
                    text(heading)
                        .key("drop-heading")
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font(type_::SECTION)
                        .color(p.text),
                )
                .child(browse)
        };
        zone = zone
            .key("import-drop-zone")
            .w_full()
            .shrink_by(0.0)
            .padding(8.0)
            .radius(8.0)
            .fill(p.bg)
            .border(
                if imp.hover_zone { 2.0 } else { 1.0 },
                if imp.hover_zone {
                    crate::appearance::accent(p)
                } else {
                    p.card_border
                },
            );
        if !blocked && current {
            zone = zone
                .on_drop_hover(|s: &mut State, over, _| s.importer.hover_zone = over)
                .on_drop_files(|s: &mut State, paths, _| {
                    s.importer.hover_zone = false;
                    s.stage_paths(paths.to_vec())
                });
        }
        main = main.child(zone);
        for (i, r) in imp.rows.iter().enumerate() {
            let issue = problem(state, r);
            let status = if r.skipped {
                "Skipped"
            } else if issue.is_some() {
                "Needs attention"
            } else {
                "Ready"
            };
            let details = if let Some(info) = &r.info {
                format!(
                    "{} · {:.3}s",
                    source_kind(info),
                    info.duration_ms as f64 / 1000.0
                )
            } else {
                if r.skipped {
                    "Not media · excluded from append".into()
                } else {
                    let issue = r.issue.as_deref().unwrap_or("");
                    if issue.contains("cannot resolve source path") {
                        "File not found or inaccessible".into()
                    } else if issue.contains("ffprobe failed") {
                        "Media could not be decoded".into()
                    } else if issue.contains("timed out") || issue.contains("time limit") {
                        "Media check timed out".into()
                    } else if issue.contains("Timeline changed") {
                        "Timeline changed · review again".into()
                    } else {
                        "Cannot inspect media · see details".into()
                    }
                }
            };
            let color = if r.skipped {
                crate::appearance::warning(p)
            } else if issue.is_some() {
                crate::appearance::error(p)
            } else {
                crate::appearance::ready(p)
            };
            let mut line = col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(filename(&r.path))
                        .font(type_::SECTION)
                        .color(p.text)
                        .truncate(),
                )
                .child(
                    text(details)
                        .font(type_::LABEL)
                        .color(p.text_secondary)
                        .truncate(),
                );
            if r.info.is_some()
                && let Some(reason) = issue
            {
                line = line.child(text(reason).font(type_::LABEL).color(color).wrap_anywhere());
            }
            main = main.child(
                row()
                    .key(format!("staged-import-row-{:?}", r.path))
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .padding(if spacious { 10.0 } else { 8.0 })
                    .border_sides([0.0, 0.0, 1.0, 0.0], p.separator)
                    .fill(if status != "Ready" {
                        p.card.mix(crate::appearance::warning(p), 0.035)
                    } else {
                        crate::appearance::sheet(p)
                    })
                    .help(format!(
                        "{} {}",
                        r.path.display(),
                        r.issue.as_deref().unwrap_or("")
                    ))
                    .child(
                        if let Some(pixels) =
                            r.info.as_ref().filter(|i| i.has_video).and_then(|i| {
                                state.thumbnails.get(&crate::thumbnails::Key::staged(i))
                            })
                        {
                            el().size(
                                if spacious { 80.0 } else { 48.0 },
                                if spacious { 45.0 } else { 27.0 },
                            )
                            .pixels_fit(pixels, rune::SurfaceFit::Fit)
                            .radius(3.0)
                            .a11y_hidden()
                        } else {
                            el().size(28.0, 28.0)
                                .radius(4.0)
                                .center()
                                .fill(if r.info.as_ref().is_some_and(|i| i.has_video) {
                                    tok::accent(0, true).alpha(0.45)
                                } else if r.info.is_some() {
                                    tok::accent(4, true).alpha(0.45)
                                } else {
                                    rune::oklch(0.55, 0.09, 70.0)
                                })
                                .child(
                                    text(if r.info.as_ref().is_some_and(|i| i.has_video) {
                                        "V"
                                    } else if r.info.is_some() {
                                        "A"
                                    } else {
                                        "!"
                                    })
                                    .font(type_::SECTION)
                                    .color(p.text)
                                    .a11y_hidden(),
                                )
                        },
                    )
                    .child(line)
                    .child(text(status).font(type_::LABEL).color(color))
                    .child(
                        button(format!("remove-staged-{i}"), "×", blocked, p)
                            .h(28.0)
                            .px(9.0)
                            .label(format!("Remove {}", filename(&r.path)))
                            .on_press(move |s: &mut State| {
                                s.importer.rows.remove(i);
                                s.importer.allow_audio_only = false;
                            }),
                    ),
            );
        }
        for (i, path) in imp.pending_paths.iter().enumerate() {
            main = main.child(
                row()
                    .key(format!("import-pending-{i}"))
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .padding(8.0)
                    .radius(5.0)
                    .fill(p.control_track)
                    .child(
                        text(filename(path))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .font(type_::SECTION)
                            .color(p.text),
                    )
                    .child(text("Checking…").font(type_::LABEL).color(p.text_secondary)),
            );
        }
    }
    let summary = if imp.committing {
        "Adding clips…".into()
    } else if imp.checking {
        "Checking local media…".into()
    } else {
        [
            (ready, "ready"),
            (skipped, "skipped"),
            (failed, "need attention"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(" · ")
    };
    let mut foot = col()
        .w_full()
        .gap(6.0)
        .pt(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.separator);
    if !summary.is_empty() {
        foot = foot.child(
            text(summary)
                .key("import-summary")
                .role("status")
                .font(type_::LABEL)
                .color(p.text_secondary),
        );
    }
    if let Some(note) = &imp.note {
        foot = foot.child(message("import-note", note, p));
    }
    if failed > 0 && !imp.checking && !imp.uncertain {
        foot = foot.child(
            text("Remove problem files or recheck before appending.")
                .key("import-problems")
                .font(type_::LABEL)
                .color(p.text_secondary),
        );
    }
    let mut actions = row()
        .key("import-resolution-actions")
        .w_full()
        .gap(6.0)
        .items_center();
    if imp.uncertain {
        actions = actions.child(
            button("refresh-import", "Refresh timeline", state.busy, p)
                .h(28.0)
                .on_press(State::refresh),
        );
    } else if current && failed > 0 && !imp.checking {
        actions = actions.child(
            button("review-import", "Recheck files", blocked, p)
                .h(28.0)
                .on_press(State::review_import),
        );
    }
    if !current && !imp.uncertain {
        foot = foot.child(
            text("Timeline changed. Review again.")
                .key("import-stale-note")
                .font(type_::LABEL)
                .color(p.text_secondary),
        );
        actions = actions.child(
            button(
                "review-import",
                "Review latest",
                blocked || state.refresh_required,
                p,
            )
            .h(28.0)
            .on_press(State::review_import),
        );
    }
    if audio_only(state) {
        actions = actions.child(
            button(
                "confirm-audio-only",
                if imp.allow_audio_only {
                    "✓ Audio-only accepted"
                } else {
                    "Allow audio-only (black video)"
                },
                blocked,
                p,
            )
            .h(28.0)
            .checked(imp.allow_audio_only)
            .on_press(|s: &mut State| s.importer.allow_audio_only = !s.importer.allow_audio_only),
        );
    }
    if imp.uncertain || !current || failed > 0 || audio_only(state) {
        foot = foot.child(actions);
    }
    if serde_json::to_vec(
        &imp.rows
            .iter()
            .filter_map(|r| r.info.as_ref().map(|i| &i.path))
            .collect::<Vec<_>>(),
    )
    .is_ok_and(|v| v.len() > MAX_IMPORT_PATH_BYTES)
    {
        foot = foot.child(message(
            "import-bytes",
            "Selected paths exceed the 48 KiB request limit. Remove some files.",
            p,
        ));
    }
    if ready > MAX_IMPORT_PATHS {
        foot = foot.child(message(
            "import-cap",
            &format!("Remove files until at most {MAX_IMPORT_PATHS} ready clips remain."),
            p,
        ));
    }
    foot = foot.child(
        row()
            .key("import-footer-actions")
            .w_full()
            .justify_end()
            .gap(8.0)
            .child(
                button(
                    "cancel-import",
                    "Cancel",
                    imp.committing || state.media_dialog_open,
                    p,
                )
                .h(32.0)
                .on_press(State::cancel_import),
            )
            .child(
                primary(
                    "append-staged",
                    &if ready == 0 {
                        "Append clips".into()
                    } else {
                        format!("Append {ready} clip{}", if ready == 1 { "" } else { "s" })
                    },
                    !can_commit(state),
                    p,
                )
                .on_press(State::commit_import),
            ),
    );
    let sheet = col()
        .key("import-sheet")
        .role("dialog")
        .label("Add media")
        .modal(false, State::cancel_import)
        .w((width - 28.0).min(740.0))
        .h((height - 28.0).min(580.0))
        .padding(20.0)
        .gap(9.0)
        .radius(10.0)
        .fill(crate::appearance::sheet(p))
        .border(1.0, p.card_border)
        .child(
            text("Add media")
                .font(tok::TextStyle::new(
                    if width >= 1400.0 { 27.0 } else { 23.0 },
                    650.0,
                ))
                .color(p.text),
        )
        .child(target)
        .child(tabs)
        .child(main)
        .child(foot);
    el().key("import-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(Color::BLACK.alpha(0.55))
        .child(sheet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ave::{model::Editor, rpc::TimelineSnapshot};
    use rune::{Env, Runtime};
    fn fixture() -> (State, PathBuf, Editor) {
        let root = std::env::temp_dir().join(format!(
            "ave-stage-ui-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("project.json");
        let mut editor = Editor::default();
        editor.create(&path).unwrap();
        let project = editor.add_track(TrackKind::Audio).unwrap();
        let mut state = State::new();
        state.client = Client::new(root.join("unused.sock"));
        state.snapshot = Some(TimelineSnapshot {
            project,
            path: Some(path),
            document_id: Some("test".into()),
            revision: "test-1".into(),
            can_undo: false,
            can_redo: false,
        });
        (state, root, editor)
    }
    fn click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
    }
    #[test]
    fn compact_dialog_target_and_native_picker_cancel_are_non_mutating() {
        let (state, root, editor) = fixture();
        let mut rt = Runtime::new(
            state,
            crate::workspace::view,
            (620.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        click(&mut rt, "select-import-track-2");
        assert_eq!(rt.state.importer.target(), 2);
        click(&mut rt, "import-media");
        assert!(rt.find("import-sheet").is_some());
        click(&mut rt, "import-target");
        click(&mut rt, "import-target-1");
        assert_eq!(rt.state.importer.target(), 1);
        click(&mut rt, "browse-files");
        assert!(rt.file_dialog_multiple());
        rt.resolve_file_dialog_files(None).unwrap();
        rt.frame(0.016);
        assert!(rt.state.importer.open && !rt.state.busy && rt.state.importer.rows.is_empty());
        click(&mut rt, "browse-folder");
        assert_eq!(rt.file_dialog().unwrap().0, rune::FileDialogKind::Folder);
        rt.resolve_file_dialog(None).unwrap();
        rt.frame(0.016);
        click(&mut rt, "cancel-import");
        assert!(!rt.state.importer.open);
        assert!(rt.state.snapshot.as_ref().unwrap().project.clips.is_empty());
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn external_drop_on_empty_audio_track_stages_without_mutating() {
        let (state, root, editor) = fixture();
        let mut rt = Runtime::new(
            state,
            crate::workspace::view,
            (1200.0, 760.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let at = rt.find("cut-track-2").unwrap();
        rt.drop_files(vec![root.join("tone.wav")], Some(at));
        rt.frame(0.016);
        assert!(rt.state.importer.open);
        assert_eq!(rt.state.importer.target(), 2);
        assert!(!rt.state.busy);
        assert!(rt.state.snapshot.as_ref().unwrap().project.clips.is_empty());
        rt.state.cancel_import();
        rt.frame(0.016);
        assert!(!rt.state.importer.open);
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_import_revalidates_removed_destination_for_next_add_media() {
        let (mut state, root, editor) = fixture();
        state.open_import(2);
        assert_eq!(state.importer.target(), 2);
        let mut rt = Runtime::new(
            state,
            crate::workspace::view,
            (1200.0, 760.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        // Simulate another client removing Audio 2 while this sheet remains open.
        rt.update(|state, _| {
            let snapshot = state.snapshot.as_mut().unwrap();
            snapshot.project.tracks.retain(|track| track.id != 2);
            snapshot.revision = "test-2".into();
            state.importer.sync_target(&snapshot.project);
        });
        assert_eq!(
            rt.state.importer.target(),
            2,
            "keep staged choice until close"
        );
        click(&mut rt, "cancel-import");
        assert!(!rt.state.importer.open);
        assert_eq!(rt.state.importer.target(), 1);

        click(&mut rt, "import-media");
        assert!(rt.state.importer.open);
        assert_eq!(rt.state.importer.target(), 1);
        assert!(rt.state.import_current());
        drop(rt);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_and_uncertain_stage_cannot_commit_and_audio_compatibility_is_explicit() {
        let (mut state, root, editor) = fixture();
        state.open_import(1);
        let path = root.join("audio.wav");
        state.importer.rows.push(Entry {
            path: path.clone(),
            info: Some(MediaInfo {
                path,
                duration_ms: 1000,
                has_audio: true,
                has_video: false,
            }),
            issue: None,
            skipped: false,
        });
        assert!(!can_commit(&state));
        state.importer.allow_audio_only = true;
        assert!(can_commit(&state));
        state.set_import_target(2);
        assert!(can_commit(&state));
        state.snapshot.as_mut().unwrap().revision = "test-2".into();
        assert!(!can_commit(&state));
        state.importer.revision = "test-2".into();
        state
            .importer
            .set_commit_error("Response lost".into(), true);
        assert!(!can_commit(&state));
        state.cancel_import();
        assert!(!state.importer.open);
        drop(state);
        drop(editor);
        std::fs::remove_dir_all(root).unwrap();
    }
}
