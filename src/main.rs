//! Command-line entry point for AVE and its local editing process.

#![forbid(unsafe_code)]

use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ave::jobs::{JobInfo, JobState};
use ave::model::TrackKind;
use ave::rpc::{self, Client, TimelineEdit};
use ave::session;
use ave::settings::SettingsPatch;
use ave::title::{Rgb, TitleAlignment, TitleBackground, TitlePatch, TitleSpec, TitleWeight};
use ave::transition::TransitionKind;
use clap::{Args as CliArgs, Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(version, about = "Agentic Video Editor")]
struct Args {
    /// Unix socket path (defaults to AVE_SOCKET or ~/.ave/server.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    /// Target a published session ID from the sessions command.
    #[arg(long, global = true, conflicts_with = "socket")]
    session: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the local editing process until interrupted.
    Serve {
        /// Publish this server to same-user clients (requires a private socket directory).
        #[arg(long)]
        discover: bool,
    },
    /// List live discoverable sessions and their active project paths as JSON.
    Sessions,
    /// Create and activate a project.
    Create { project: PathBuf },
    /// Open and activate a saved project.
    Open { project: PathBuf },
    /// Import and append a clip to the default video track.
    AddClip { media: PathBuf },
    /// Import media at an explicit position on a track.
    PlaceClip {
        media: PathBuf,
        track_id: u64,
        start_ms: u64,
    },
    /// Move an existing clip to an explicit track and position in milliseconds.
    MoveClip {
        clip_id: u64,
        track_id: u64,
        start_ms: u64,
    },
    /// Add a video or audio track at the top of the stack.
    AddTrack { kind: TrackType },
    /// Move a track to a zero-based index in the bottom-to-top order.
    ReorderTrack { track_id: u64, to_index: usize },
    /// Set a clip's source in and out points in milliseconds.
    Trim {
        /// Stable clip ID from the timeline.
        clip_id: u64,
        /// Inclusive source in point.
        source_in_ms: u64,
        /// Exclusive source out point.
        source_out_ms: u64,
    },
    /// Move a clip to its final index on a ripple track.
    Reorder {
        /// Stable clip ID from the timeline.
        clip_id: u64,
        /// Zero-based destination index after the move.
        to_index: usize,
    },
    /// Undo the last timeline edit in the active session.
    Undo,
    /// Add, edit, or remove text overlays and title cards.
    Title {
        #[command(subcommand)]
        command: TitleCommand,
    },
    /// Add, resize, or remove fades and cross-dissolves.
    Transition {
        #[command(subcommand)]
        command: TransitionCommand,
    },
    /// Print the active timeline as JSON.
    Timeline,
    /// Show or change the project's default resolution and frame rate.
    Settings {
        #[command(flatten)]
        settings: SettingsOptions,
    },
    /// Render a temporary MP4 preview of the active timeline.
    Preview {
        /// Wait for the render to finish before printing its result.
        #[arg(long)]
        wait: bool,
    },
    /// Render the active timeline to a new MP4 file.
    Export {
        /// A new .mp4 file in an existing directory.
        output: PathBuf,
        /// Wait for the render to finish before printing its result.
        #[arg(long)]
        wait: bool,
        #[command(flatten)]
        settings: SettingsOptions,
    },
    /// Print the latest state of a render job.
    JobStatus { id: u64 },
    /// Wait for a render job to reach a terminal state.
    WaitJob { id: u64 },
    /// Cancel an in-progress render job.
    CancelJob { id: u64 },
}

#[derive(CliArgs)]
struct SettingsOptions {
    /// Output canvas width in pixels (even).
    #[arg(long)]
    width: Option<u32>,
    /// Output canvas height in pixels (even).
    #[arg(long)]
    height: Option<u32>,
    /// Output frames per second (24, 25, 30, 50, or 60).
    #[arg(long)]
    fps: Option<u32>,
}

impl From<SettingsOptions> for SettingsPatch {
    fn from(options: SettingsOptions) -> Self {
        Self {
            width: options.width,
            height: options.height,
            fps: options.fps,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum TrackType {
    Video,
    Audio,
}

#[derive(Subcommand)]
enum TransitionCommand {
    /// Cross-dissolve across an adjacent cut on one track.
    Dissolve {
        /// Outgoing clip ID.
        from_clip_id: u64,
        /// Incoming clip ID.
        to_clip_id: u64,
        /// Duration in milliseconds.
        duration_ms: u64,
    },
    /// Fade a clip in from black and silence.
    FadeIn {
        clip_id: u64,
        /// Duration in milliseconds.
        duration_ms: u64,
    },
    /// Fade a clip out to black and silence.
    FadeOut {
        clip_id: u64,
        /// Duration in milliseconds.
        duration_ms: u64,
    },
    /// Change a transition's duration in milliseconds.
    Resize {
        transition_id: u64,
        duration_ms: u64,
    },
    /// Remove a transition and leave its clips in place.
    Remove { transition_id: u64 },
}

impl From<TransitionCommand> for TimelineEdit {
    fn from(command: TransitionCommand) -> Self {
        match command {
            TransitionCommand::Dissolve {
                from_clip_id,
                to_clip_id,
                duration_ms,
            } => Self::AddTransition {
                kind: TransitionKind::CrossDissolve {
                    from_clip_id,
                    to_clip_id,
                },
                duration_ms,
            },
            TransitionCommand::FadeIn {
                clip_id,
                duration_ms,
            } => Self::AddTransition {
                kind: TransitionKind::FadeIn { clip_id },
                duration_ms,
            },
            TransitionCommand::FadeOut {
                clip_id,
                duration_ms,
            } => Self::AddTransition {
                kind: TransitionKind::FadeOut { clip_id },
                duration_ms,
            },
            TransitionCommand::Resize {
                transition_id,
                duration_ms,
            } => Self::ResizeTransition {
                transition_id,
                duration_ms,
            },
            TransitionCommand::Remove { transition_id } => Self::RemoveTransition { transition_id },
        }
    }
}

#[derive(Subcommand)]
enum TitleCommand {
    /// Add a title above the video tracks.
    Add {
        /// Text to display. An explicit newline starts a new line.
        #[arg(long, allow_hyphen_values = true)]
        text: String,
        #[command(flatten)]
        fields: TitleFields,
    },
    /// Update only the specified fields of a title.
    Edit {
        /// Stable title ID from the timeline.
        title_id: u64,
        /// Replacement text.
        #[arg(long, allow_hyphen_values = true)]
        text: Option<String>,
        /// Make the title background transparent.
        #[arg(long, conflicts_with = "background")]
        clear_background: bool,
        #[command(flatten)]
        fields: TitleFields,
    },
    /// Remove a title from the timeline.
    Remove { title_id: u64 },
}

#[derive(CliArgs)]
struct TitleFields {
    /// Timeline start in milliseconds.
    #[arg(long)]
    start_ms: Option<u64>,
    /// Length on the timeline in milliseconds.
    #[arg(long)]
    duration_ms: Option<u64>,
    /// Horizontal text anchor as a percentage of the canvas width.
    #[arg(long)]
    x_percent: Option<u8>,
    /// Vertical text center as a percentage of the canvas height.
    #[arg(long)]
    y_percent: Option<u8>,
    /// How the text aligns to its horizontal anchor.
    #[arg(long)]
    alignment: Option<AlignmentArg>,
    /// Text size in pixels on a 720p canvas.
    #[arg(long)]
    size_px: Option<u16>,
    /// Inter font weight.
    #[arg(long)]
    weight: Option<WeightArg>,
    /// Text color in #RRGGBB form.
    #[arg(long)]
    color: Option<Rgb>,
    /// Solid title-card background in #RRGGBB form.
    #[arg(long)]
    background: Option<Rgb>,
}

#[derive(Clone, Copy, ValueEnum)]
enum AlignmentArg {
    Left,
    Center,
    Right,
}

impl From<AlignmentArg> for TitleAlignment {
    fn from(value: AlignmentArg) -> Self {
        match value {
            AlignmentArg::Left => Self::Left,
            AlignmentArg::Center => Self::Center,
            AlignmentArg::Right => Self::Right,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum WeightArg {
    Regular,
    Semibold,
}

impl From<WeightArg> for TitleWeight {
    fn from(value: WeightArg) -> Self {
        match value {
            WeightArg::Regular => Self::Regular,
            WeightArg::Semibold => Self::Semibold,
        }
    }
}

impl From<TitleCommand> for TimelineEdit {
    fn from(command: TitleCommand) -> Self {
        match command {
            TitleCommand::Add { text, fields } => {
                let mut title = TitleSpec::default();
                fields.patch(Some(text), false).apply_to(&mut title);
                Self::AddTitle { title }
            }
            TitleCommand::Edit {
                title_id,
                text,
                clear_background,
                fields,
            } => Self::EditTitle {
                title_id,
                changes: fields.patch(text, clear_background),
            },
            TitleCommand::Remove { title_id } => Self::RemoveTitle { title_id },
        }
    }
}

impl TitleFields {
    fn patch(self, text: Option<String>, clear_background: bool) -> TitlePatch {
        TitlePatch {
            text,
            start_ms: self.start_ms,
            duration_ms: self.duration_ms,
            x_percent: self.x_percent,
            y_percent: self.y_percent,
            alignment: self.alignment.map(Into::into),
            size_px: self.size_px,
            weight: self.weight.map(Into::into),
            color: self.color,
            background: self
                .background
                .map(TitleBackground::Solid)
                .or_else(|| clear_background.then_some(TitleBackground::Transparent)),
        }
    }
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ave: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    if matches!(args.command, Command::Sessions) {
        if args.session.is_some() || args.socket.is_some() {
            return Err("sessions does not take --session or --socket".into());
        }
        return write_json(&session::list()?);
    }
    if matches!(args.command, Command::Serve { .. }) && args.session.is_some() {
        return Err("serve does not take --session".into());
    }
    let (socket, client) = match args.session {
        Some(id) => {
            let socket = session::resolve(&id)?.socket;
            let client = Client::for_session(socket.clone(), id);
            (socket, client)
        }
        None => {
            let socket = args.socket.unwrap_or_else(rpc::default_socket);
            let client = Client::new(socket.clone());
            (socket, client)
        }
    };
    let project = match args.command {
        Command::Sessions => unreachable!("sessions handled before selecting a socket"),
        Command::Serve { discover } => {
            let shutdown = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&shutdown);
            ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
            let result = if discover {
                rpc::serve_discoverable(&socket, &shutdown)
            } else {
                rpc::serve(&socket, &shutdown)
            };
            result.map_err(|error| format!("serve on {}: {error}", socket.display()))?;
            return Ok(());
        }
        Command::Create { project } => client.create(&project)?,
        Command::Open { project } => client.open(&project)?,
        Command::AddClip { media } => client.add_clip(&media)?,
        Command::PlaceClip {
            media,
            track_id,
            start_ms,
        } => client.place_clip(&media, track_id, start_ms, None)?.project,
        Command::MoveClip {
            clip_id,
            track_id,
            start_ms,
        } => {
            client
                .edit(
                    TimelineEdit::MoveClip {
                        clip_id,
                        track_id,
                        start_ms,
                    },
                    None,
                )?
                .project
        }
        Command::AddTrack { kind } => {
            let kind = match kind {
                TrackType::Video => TrackKind::Video,
                TrackType::Audio => TrackKind::Audio,
            };
            client.edit(TimelineEdit::AddTrack { kind }, None)?.project
        }
        Command::ReorderTrack { track_id, to_index } => {
            client
                .edit(TimelineEdit::ReorderTrack { track_id, to_index }, None)?
                .project
        }
        Command::Trim {
            clip_id,
            source_in_ms,
            source_out_ms,
        } => {
            client
                .edit(
                    TimelineEdit::Trim {
                        clip_id,
                        source_in_ms,
                        source_out_ms,
                    },
                    None,
                )?
                .project
        }
        Command::Reorder { clip_id, to_index } => {
            client
                .edit(TimelineEdit::Reorder { clip_id, to_index }, None)?
                .project
        }
        Command::Undo => client.edit(TimelineEdit::Undo, None)?.project,
        Command::Title { command } => client.edit(command.into(), None)?.project,
        Command::Transition { command } => client.edit(command.into(), None)?.project,
        Command::Timeline => client.timeline()?,
        Command::Settings { settings } => {
            let settings = settings.into();
            let settings = if settings == SettingsPatch::default() {
                client.settings()?
            } else {
                client
                    .edit(TimelineEdit::SetSettings { settings }, None)?
                    .project
                    .settings
            };
            return write_json(&settings);
        }
        Command::Preview { wait } => {
            return report_started_job(&client, client.render_preview(None)?, wait);
        }
        Command::Export {
            output,
            wait,
            settings,
        } => {
            let job = client.export_with_settings(&output, None, settings.into())?;
            return report_started_job(&client, job, wait);
        }
        Command::JobStatus { id } => return write_json(&client.job_status(id)?),
        Command::WaitJob { id } => return render_result(&client, client.job_status(id)?, true),
        Command::CancelJob { id } => return write_json(&client.cancel_job(id)?),
    };
    write_json(&project)
}

fn report_started_job(client: &Client, job: JobInfo, wait: bool) -> Result<(), Box<dyn Error>> {
    if wait {
        eprintln!("AVE render job {}", job.id);
    }
    render_result(client, job, wait)
}

fn render_result(client: &Client, mut job: JobInfo, wait: bool) -> Result<(), Box<dyn Error>> {
    if wait {
        while job.state == JobState::Running {
            thread::sleep(Duration::from_millis(150));
            job = client.job_status(job.id)?;
        }
    }
    write_json(&job)?;
    if wait && job.state != JobState::Succeeded {
        let message = job.error.as_deref().unwrap_or("render did not complete");
        return Err(format!("job {}: {message}", job.id).into());
    }
    Ok(())
}

fn write_json(value: &impl serde::Serialize) -> Result<(), Box<dyn Error>> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}
