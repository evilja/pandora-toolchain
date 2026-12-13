use pandora_toolchain::lib::mpeg::core::video_metadata_args;
use pandora_toolchain::lib::mpeg::{
    core::{
        FFmpeg, FfmpegParams, do_comm_encode_ffmpeg}, preset::{
        CONCAT, CONCAT_LEGACY, ResolvedPreset, resolve as resolve_preset
    }, probe::{
        ConcatMedia, ffprobe_concat_media, ffprobe_estimated_frames, ffprobe_frame,
        ffprobe_duration_millis, ffprobe_framerate, ffprobe_lang,
        ffprobe_samplerate, ffprobe_audio_codec
    }
};
use tokio::{fs::File, io::AsyncWriteExt, time::{Duration, Instant}};
use pandora_toolchain::{pn_data, pn_emit, pn_schema};
use pandora_toolchain::lib::mpeg::core::RpbData;
use pandora_toolchain::lib::bin::resolve_runtime_binary;
use pandora_toolchain::lib::mpeg::hls::{HlsNames, HlsSegmentType, DEFAULT_NAME_TEMPLATE};
use pandora_toolchain::lib::mpeg::probe::{ffprobe_dimensions, ffprobe_video_codec, ffprobe_video_height};
use pandora_toolchain::lib::mpeg::logo::{
    DEFAULT_LOGO_MARGIN, DEFAULT_LOGO_OPACITY, LogoPeriod, LogoPlacement, LogoPosition,
    compose_logo_filter, escape_filter_value,
};
use pandora_toolchain::lib::secret::{random_short_id, random_uuid_v4};
use pandora_toolchain::lib::logging::diag::{exit_reason, memory_line, process_rss_mib, tail_line};
use pandora_toolchain::lib::logging::tool::ToolLog;
use pandora_toolchain::lib::mpeg::studio::{studio_ffmpeg_params, write_ffconcat, StudioRenderManifest};
use pandora_toolchain::lib::mpeg::subs::{ExtractOutcome, extract_subtitle, ffprobe_subtitle_streams};
use pandora_toolchain::lib::mpeg::caramel::{
    AotCrf, FrameRange, SceneRequest, VerifyEncoder, VerifyRequest, VerifySample, probe_encoder, probe_source, run_scene_analysis,
    run_verification, scene_crf, summary_line,
};
use pandora_toolchain::lib::mpeg::caramel_lab::{LabGuide, LabRequest, LabSample, read_dataset, run_lab, series_key};
use pandora_toolchain::lib::mpeg::caramel_train::{self, ModelGuide, TrainRequest, train_dataset};
use pandora_toolchain::lib::mpeg::preset::apply_x264_zones;
use pandora_toolchain::lib::mpeg::fonts;
use pandora_toolchain::lib::protocol::core::{Protocol, Schema, ToolInfo};
use std::str::FromStr;
use clap::Parser;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use std::borrow::Cow;

#[derive(Parser, Debug)]
#[command(
    name = "pnmpeg",
    version = "0.1.1",
    about = "Pandora 4 Chiri FFmpeg wrapper",
    long_about = None
)]
struct Args {
    /// Use GPU encoder (nvenc / vaapi / mesa)
    #[arg(long)]
    gpu: bool,

    /// Use x264 software encoder
    #[arg(long)]
    x264: bool,

    #[arg(long)]
    pseudolossless: bool,

    /// x264 veryslow at CRF 18 with untouched x264 defaults
    #[arg(long)]
    veryslow: bool,

    /// The x264 preset downscaled to at most 720 lines
    #[arg(long = "720p")]
    p720: bool,

    /// The x264 preset downscaled to at most 480 lines
    #[arg(long = "480p")]
    p480: bool,

    /// Encode with the named preset, from `DB/config/global/presets/<name>.toml` if it exists and
    /// the built-in table otherwise. The equivalent of the flags above, and the only way to reach
    /// a preset that exists solely as a file.
    #[arg(long)]
    preset: Option<String>,

    #[arg(long)]
    concat: bool,

    #[arg(long)]
    dummy: bool,

    /// Render a serialized Pandora Studio manifest.
    #[arg(long)]
    studio: bool,

    /// Plan natural IDR boundaries from a growing download-prefix sidecar.
    #[arg(long)]
    plan_prefix: bool,

    /// Continuously encode a growing prefix with one persistent x264 instance.
    #[arg(long, hide = true)]
    linear_prefix: bool,

    #[arg(long, hide = true)]
    aot_job_id: Option<u64>,

    /// Internal: encode one speculative natural-IDR chunk.
    #[arg(long, hide = true)]
    aot_chunk: bool,

    #[arg(long, hide = true)]
    aot_stopfile: Option<String>,

    #[arg(long, hide = true)]
    aot_busyfile: Option<String>,

    #[arg(long, hide = true)]
    aot_lockfile: Option<String>,

    #[arg(long, hide = true)]
    start_frame: Option<u64>,

    #[arg(long, hide = true)]
    frame_count: Option<u64>,

    #[arg(long, hide = true)]
    video_width: Option<u32>,

    #[arg(long, hide = true)]
    video_height: Option<u32>,

    #[arg(long, hide = true)]
    fps_num: Option<u32>,

    #[arg(long, hide = true)]
    fps_den: Option<u32>,

    /// CRF of an `--aot-chunk` encode: a number, or `caramel-analysis[:<anchor>]` for a CRF per
    /// scene around the anchor. With `--caramel-report`, a number is the anchor.
    #[arg(long, hide = true)]
    aot_crf: Option<AotCrf>,

    /// Internal: how an `--aot-chunk` under caramel-analysis decides its scenes, as the planner
    /// wrote it (`pnx264::scenes::SceneCrf::to_arg`).
    #[arg(long, hide = true)]
    aot_caramel: Option<String>,

    /// Run Caramel Analysis on --input and write its JSON report — every scene and the CRF it
    /// gets — to --output (`-` for stdout). The anchor is the selected preset's CRF;
    /// `--start-frame`/`--frame-count` limit it to a range.
    #[arg(long)]
    caramel_report: bool,

    /// With --caramel-report: also encode the scenes moved furthest from the anchor, each at its
    /// own CRF and at fixed CRFs, and measure them. `auto` compares with the anchor, or give a
    /// comma-separated list of fixed CRFs.
    #[arg(long)]
    caramel_verify: Option<String>,

    /// With --caramel-report: test-encode the scenes the model raises far and settle them on what
    /// that measured, as encodes did before the gain held the tail without them. For comparing.
    #[arg(long)]
    caramel_probe: bool,

    /// With --caramel-report, or an encode: decide with the model in this file instead of the
    /// installed one, without installing it. For setting a candidate beside the model in use on
    /// whole episodes.
    #[arg(long)]
    caramel_model_file: Option<String>,

    /// Print every scene Caramel Analysis decides to stderr as the encode goes: when it runs, the
    /// CRF the model chose, and what its test encode made of it. An x264 preset encodes with
    /// Caramel Analysis under it even when it is a fixed-CRF preset. Implies --linear, so the
    /// scenes are printed in the order they play.
    #[arg(long)]
    debug: bool,

    /// Encode in one ffmpeg pass even when the preset encodes in parallel chunks. Under Caramel
    /// Analysis the whole file's scenes are decided first and applied as x264 zones.
    #[arg(long)]
    linear: bool,

    /// Measure scenes of --input for Caramel's dataset: each is encoded at several CRFs with the
    /// selected preset's x264 settings and measured against the source. Samples are appended to
    /// --output, a JSON-lines file; the other `.jsonl` files beside it say what is already known.
    #[arg(long)]
    caramel_lab: bool,

    /// With --caramel-lab: how many scenes of this source the dataset should hold.
    #[arg(long, default_value_t = 40)]
    lab_scenes: usize,

    /// With --caramel-lab: encode every scene at exactly these CRFs instead of searching.
    #[arg(long)]
    lab_crfs: Option<String>,

    /// With --caramel-lab: CRFs every scene is also encoded at with the deband treatment
    /// (`gradfun` and a weaker deblock), kept apart from its curves. None by default.
    #[arg(long, default_value = "")]
    lab_deband_crfs: String,

    /// With --caramel-lab: the most encodes a searched scene gets.
    #[arg(long, default_value_t = 7)]
    lab_points: usize,

    /// With --caramel-lab: scenes measured at once.
    #[arg(long, default_value_t = 3)]
    lab_workers: usize,

    /// With --caramel-lab: verify the decisions in this file (`<output>.caramel-decisions`, written
    /// by an encode of --input) instead of choosing scenes: its raised scenes and the kept ones that
    /// look like missed savings, at most --lab-scenes of them, each with a verdict.
    #[arg(long)]
    lab_verify: Option<String>,

    /// With --caramel-lab: the source's id in the dataset (default: the input's file name) and the
    /// series it belongs to (default: read from the file name).
    #[arg(long)]
    lab_source: Option<String>,

    #[arg(long)]
    lab_series: Option<String>,

    /// Give the samples of --input in the dataset file --output the whole-scene features they were
    /// measured without. --lab-source names the source as the lab did (default: the input's file
    /// name); --input must be the file they were measured from.
    #[arg(long)]
    caramel_backfill: bool,

    /// Train a Caramel model on the dataset directory given as --input and print what it scored
    /// on sources it was not trained on. --output, when it is not `-`, gets the candidate as a
    /// model file. The exit code is 0 for a candidate that may replace the model in use and 4 for
    /// one that may not.
    #[arg(long)]
    caramel_train: bool,

    /// With --caramel-train: install the candidate when it is accepted, so encodes that start
    /// afterwards decide with it.
    #[arg(long)]
    train_install: bool,

    /// With --caramel-train: take what typical content scores from this dataset instead of from
    /// the model in use.
    #[arg(long)]
    train_refit: bool,

    #[arg(long, default_value_t = 1)]
    train_seed: u64,

    /// With --caramel-train: the width of each hidden layer of a network (default `32,32`) and
    /// how many networks are trained per fold of the dataset (default 2; there are five folds).
    #[arg(long)]
    train_hidden: Option<String>,

    #[arg(long)]
    train_networks: Option<usize>,

    #[arg(long, hide = true)]
    train_decay: Option<f64>,

    #[arg(long, hide = true)]
    train_rate: Option<f64>,

    #[arg(long, hide = true)]
    train_epochs: Option<usize>,

    /// With --caramel-train: write to this file, one JSON line per scene and anchor, what the
    /// networks that never trained on a scene's series voted for it and what its encodes allowed.
    #[arg(long)]
    train_scenes: Option<String>,

    /// With --caramel-train: what the networks are fed. `opening` (the default) is the features of
    /// a scene's first frames, as encoders decide today; `scene` is the features of all of it, for
    /// the samples that have them; `paired` is the opening features of only those samples, so the
    /// two are compared on the same scenes. `fast` reads each scene's fast encode as well, for the
    /// samples that have one; `fast-paired` is the opening features alone of those samples.
    #[arg(long, default_value = "opening")]
    train_features: String,

    /// With --caramel-train --train-features fast: read only the first N inputs, to compare a model
    /// with one trained before the later inputs existed (31 leaves the banding the source is ready
    /// to show out, of the model and its base; 30 the fast encode's banding too).
    #[arg(long)]
    train_inputs: Option<usize>,

    #[arg(long, hide = true)]
    aot_preset: Option<String>,

    #[arg(long, hide = true)]
    aot_tune: Option<String>,

    #[arg(long, hide = true)]
    aot_profile: Option<String>,

    #[arg(long, hide = true)]
    aot_level: Option<String>,

    #[arg(long, hide = true)]
    aot_x264_params: Option<String>,

    /// Extract every text subtitle track of --input into the --output directory.
    #[arg(long)]
    extractsubs: bool,

    #[arg(long)]
    legacyconcat: bool,

    #[arg(long)]
    joinconcat: bool,

    #[arg(long)]
    joinass: bool,

    /// Input file
    #[arg(short, long)]
    input: String,

    /// Output file
    #[arg(short, long)]
    output: String,

    /// ASS subtitle file
    #[arg(short, long)]
    ass: Option<String>,

    /// Language to search in input file
    #[arg(short, long)]
    lang: Option<String>,

    #[arg(short, long)]
    subinput: Option<String>,

    /// Additional inputs for join modes, or legacy individual intro candidates.
    #[arg(short, long, num_args = 0..)]
    candidate: Vec<String>,

    /// Folder containing the retained variants for one intro group.
    #[arg(long)]
    intro_dir: Option<String>,

    /// Folder containing the retained variants for one outro group.
    #[arg(long)]
    outro_dir: Option<String>,

    /// Preset whose encoder settings make a retained intro or outro compatible with an encoded
    /// episode. One preset serves both: the episode they are joined to is the same file.
    #[arg(long)]
    intro_preset: Option<String>,

    /// Image watermark burned into every frame, composited after the preset's own filter chain.
    #[arg(long)]
    logo: Option<String>,

    /// Nine-point anchor the logo sits at, e.g. `top-right`.
    #[arg(long)]
    logo_position: Option<String>,

    /// Pixels between the logo and the frame edges it is anchored to.
    #[arg(long)]
    logo_margin: Option<u32>,

    /// Logo alpha as a percentage, 1-100.
    #[arg(long)]
    logo_opacity: Option<u8>,

    /// Logo width as a percentage of the output frame width. Omitted keeps the image's own size.
    #[arg(long)]
    logo_width: Option<u8>,

    /// How often the logo shows and for how long, as `<every>:<visible>` — `5m:20s`. Omitted draws
    /// it on every frame.
    #[arg(long)]
    logo_period: Option<String>,

    #[arg(long)]
    negkey: Option<String>,

    #[arg(long)]
    negotiator: Option<String>,

    #[arg(long)]
    negver: Option<String>,

    /// Write the final video/audio mux as HLS into this directory instead of an MP4 at --output.
    #[arg(long)]
    hls: Option<String>,

    /// Template the HLS output files are named after: %uuid%, %random%, and %res%.
    #[arg(long = "hls-name")]
    hls_name: Option<String>,

    #[arg(long)]
    cancelfile: Option<String>,

    #[arg(long)]
    logfile: Option<String>,
}

impl Args {
    // The worker passes the job's server template; a hand-run pnmpeg and an older worker that does
    // not send one both get the default, so `--hls` on its own still produces a servable layout.
    fn hls_name_template(&self) -> &str {
        match self.hls_name.as_deref().map(str::trim) {
            Some(template) if !template.is_empty() => template,
            _ => DEFAULT_NAME_TEMPLATE,
        }
    }

    // The image watermark this run burns in, or None when the server configured none. A `--logo`
    // whose file is not there is None as well rather than fatal: the encode still has a release to
    // produce, and refusing it would strand every job on that server.
    fn logo(&self) -> Option<(String, LogoPlacement)> {
        let path = self.logo.as_deref().map(str::trim).filter(|path| !path.is_empty())?;
        if !Path::new(path).is_file() {
            eprintln!("pnmpeg: --logo `{path}` is not a readable file; encoding without it");
            return None;
        }
        let placement = LogoPlacement {
            // An unknown name would silently move the logo, so it is refused back to the default
            // the same way a missing one is — and said out loud, because the two differ.
            position: match self.logo_position.as_deref() {
                None => LogoPosition::default(),
                Some(name) => match LogoPosition::from_name(name) {
                    Some(position) => position,
                    None => {
                        eprintln!("pnmpeg: unknown --logo-position `{name}`; using the default");
                        LogoPosition::default()
                    }
                },
            },
            margin: self.logo_margin.unwrap_or(DEFAULT_LOGO_MARGIN),
            opacity: self.logo_opacity.unwrap_or(DEFAULT_LOGO_OPACITY),
            width_percent: self.logo_width,
            // Refused back to no period the same way an unknown position is refused back to the
            // default: a logo drawn on every frame is a watermark that is merely too eager, and a
            // half-read cadence would be one that appears at times nobody chose.
            period: match self.logo_period.as_deref() {
                None => None,
                Some(value) => match LogoPeriod::parse(value) {
                    Ok(period) => Some(period),
                    Err(reason) => {
                        eprintln!("pnmpeg: --logo-period `{value}` ignored: {reason}");
                        None
                    }
                },
            },
        };
        Some((path.to_string(), placement.sanitized()))
    }
}

// The width of the frame the logo is composited onto, which is the width the encode *outputs* and
// not the source's: the overlay is appended after the preset's own chain, so a downscaling preset
// has already shrunk the picture by the time the logo lands on it.
//
// Only consulted for a percentage width. Nothing is probed without one, which is what keeps a logo
// sized in its own pixels off the ffprobe path entirely.
fn logo_frame_width(input: &str, preset: Option<&ResolvedPreset>, log: &mut ToolLog) -> Option<u32> {
    let (width, height) = log.step(
        &format!("ffprobe dimensions {} (for the logo's percentage width)", input),
        || ffprobe_dimensions(Path::new(input)),
    )?;
    if width == 0 || height == 0 {
        return None;
    }
    // The scale filters cap rather than target, so a source already below the cap keeps its width.
    let capped = match scale_height(preset) {
        Some(cap) if height > cap => {
            ((width as u64 * cap as u64 + height as u64 / 2) / height as u64) as u32
        }
        _ => width,
    };
    Some(capped.max(1))
}

// The image watermark this run burns in, resolved once so every encode path applies the same
// picture in the same place. The foreground encode, the speculative linear prefix it adopts, and
// the parallel chunk encoders all go through `apply`: a prefix encoded without the logo would be
// adopted into the middle of a release that has one, and half an episode would carry it.
#[derive(Clone, Debug, Default)]
struct LogoOverlay {
    logo: Option<(String, LogoPlacement)>,
    frame_width: Option<u32>,
}

impl LogoOverlay {
    fn resolve(args: &Args, preset: Option<&ResolvedPreset>, log: &mut ToolLog) -> Self {
        let Some(logo) = args.logo() else {
            return LogoOverlay::default();
        };
        // Probed only for a percentage width. A logo sized in its own pixels never touches ffprobe.
        let frame_width = logo
            .1
            .width_percent
            .and_then(|_| logo_frame_width(&args.input, preset, log));
        log.line(&format!(
            "logo {} at {} margin={} opacity={} width={:?}% period={} frame_width={:?}",
            logo.0,
            logo.1.position.name(),
            logo.1.margin,
            logo.1.opacity,
            logo.1.width_percent,
            logo.1.period.map(|period| period.label()).unwrap_or_else(|| "every frame".to_string()),
            frame_width,
        ));
        LogoOverlay {
            logo: Some(logo),
            frame_width,
        }
    }

    // Appends the overlay to a preset's filter chain, or hands the chain back untouched when no
    // logo is configured.
    fn apply(&self, base_filter: String) -> String {
        match &self.logo {
            None => base_filter,
            Some((path, placement)) => {
                compose_logo_filter(&base_filter, path, placement, self.frame_width)
            }
        }
    }

    // What makes a speculative prefix adoptable by this encode. It is `aot_compatibility` computed
    // over the filter chain that will actually run, so the logo is part of it: without that, a
    // prefix speculated before a logo was configured has the same key as one speculated after, and
    // the foreground encode would mux the first minutes of a release that has no watermark into one
    // that does. With no logo on either side this is byte-identical to the preset's own key, so
    // nothing about an unwatermarked server changes.
    fn compatibility(&self, preset: &ResolvedPreset) -> String {
        let mut parts = vec![self.apply(preset.video_filter().unwrap_or_default())];
        parts.extend(preset.video_encoder_args());
        parts.join("\u{1f}")
    }
}

// The `-vf` chain a chunk decoder runs, before the logo is appended. Taken from the preset rather
// than hardcoded, because the chunks are assembled into one file and every one of them has to have
// been through the same filters as the others.
fn chunk_base_filter(preset: Option<&ResolvedPreset>) -> String {
    preset
        .and_then(ResolvedPreset::video_filter)
        .unwrap_or_else(|| format!("ass={},format=yuv420p", pnx264::linear::SUBTITLE_TOKEN))
}

#[inline]
fn wrap(a: &str) -> String { return String::from(a) }

// The frame height the selected preset caps its output at, if it caps one at all. It is a cap and
// not a target: the scale filters never upscale a source that is already smaller than this. Read
// out of the preset's own filter chain, so a preset file that scales is named after what it
// actually produced rather than after the flag it was reached by.
fn scale_height(preset: Option<&ResolvedPreset>) -> Option<u32> {
    preset.and_then(ResolvedPreset::scale_height)
}

// The settings the ahead-of-time encoder drives libx264 with.
//
// These come from the selected preset rather than from a table of their own. The speculative prefix
// and the foreground encode have to agree exactly — the output file is one half of each — and a
// second copy of the numbers could only ever agree with the built-ins. A preset file would have
// left the prefix at the compiled CRF and the rest of the episode at the configured one, in one
// file, with nothing downstream able to tell.
// Whether this run may adopt the prefix the download worker encoded speculatively, and whether it
// splits the episode across parallel encoders instead. Both are named rather than inlined at the
// branch so a test can hold them to the same answers the boolean flags used to give — the whole of
// this regression was four readings of the flags drifting apart from the preset actually in use.
fn adopts_linear_prefix(preset: Option<&ResolvedPreset>) -> bool {
    preset.is_some_and(|preset| preset.wants_linear_aot() && !preset.wants_chunked_encode())
}

// A preset's `-vf` chain with its subtitle step taken out: what an encode given no `--ass` runs, so
// a video can be encoded on its own — to try Caramel on it, say, or with an ffmpeg built without
// libass. A chain left with nothing to do passes frames through.
fn without_subtitles(chain: &str) -> String {
    let step = r"ass=INPUTFILEASS(?::[^,]*)?";
    let mut out = chain.to_string();
    for pattern in [format!("{step},"), format!(",{step}"), step.to_string()] {
        out = regex::Regex::new(&pattern).unwrap().replace_all(&out, "").into_owned();
    }
    if out.trim().is_empty() { "null".to_string() } else { out }
}

// Installs the fonts the source video carries before anything burns its subtitles in, so libass
// finds them through fontconfig like any font installed with `/font`. Every run that renders
// subtitles onto the episode harvests: the download-time planners (which read a growing file and
// so wait for its header first) and the foreground encode. AOT chunks are children of the planner
// and find the fonts it already installed; joins, Studio and the concat pass render nothing from
// the source's subtitles.
fn harvest_source_fonts(args: &Args, log: &mut ToolLog) {
    if args.ass.is_none()
        || args.aot_chunk
        || args.extractsubs
        || args.studio
        || args.concat
        || args.legacyconcat
        || args.joinconcat
        || args.joinass
    {
        return;
    }
    let source = if args.linear_prefix || args.plan_prefix {
        let waited = std::time::Instant::now();
        match fonts::wait_for_prefix_header(Path::new(&args.input), args.cancelfile.as_deref().map(Path::new)) {
            Some(source) => {
                log.line(&format!(
                    "embedded fonts: container header of {} available after {:.1}s",
                    source.display(),
                    waited.elapsed().as_secs_f64()
                ));
                source
            }
            None => {
                log.line("embedded fonts: the download's header never arrived; encoding without the source's fonts");
                return;
            }
        }
    } else {
        PathBuf::from(&args.input)
    };
    let started = std::time::Instant::now();
    let harvest = fonts::harvest_embedded_fonts(&source, &mut |line| log.line(line));
    if harvest.found > 0 {
        log.line(&format!("{} ({:.2}s)", fonts::describe(&harvest), started.elapsed().as_secs_f64()));
    }
}

fn encodes_in_chunks(preset: Option<&ResolvedPreset>) -> bool {
    preset.is_some_and(ResolvedPreset::wants_chunked_encode)
}

// Whether this invocation takes the chunked path: a chunking preset, and none of the flags that
// force one ffmpeg process instead.
fn chunked_run(preset: Option<&ResolvedPreset>, args: &Args) -> bool {
    encodes_in_chunks(preset) && !args.concat && !args.legacyconcat && !args.linear && !args.debug
}

// Whether this run is a background encode: one that only runs while no ordinary encode does, and
// stops for as long as one is.
//
// It takes both a preset to encode with and the marker files to gate on, and the marker files are
// the whole of the answer. Which jobs are background work is the encode worker's decision, not this
// process's: a preset that declared itself so, or an encode that overtook a job whose input has
// not arrived yet — a queue this side of the run knows nothing about. Their absence is therefore
// not a half-configured idle encode, it is every other encode there has ever been.
fn runs_idle_gated(preset: Option<&ResolvedPreset>, args: &Args) -> bool {
    preset.is_some() && args.aot_busyfile.is_some()
}

// The gated encode this process runs itself, for a background preset with no speculative prefix to
// adopt — a cached or duplicate input, a preset that does not encode ahead, or a planner that died.
//
// It is deliberately the *same* machinery the download worker's speculation uses, run against a
// finished file instead of a growing one: one ffmpeg process fed through a gate that stops handing
// it bytes while an ordinary encode holds the foreground marker. The encoder is never killed and
// never restarted, so a pause costs nothing and resuming re-encodes nothing — its rate control,
// lookahead and frame history are all still in memory where it left them.
struct IdleGatedEncode {
    handle: Option<std::thread::JoinHandle<()>>,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl IdleGatedEncode {
    // The error the encode thread ended with, if it ended badly. Read after the handoff has stopped
    // waiting: the thread removes its own state file on the way out, which is what stops the
    // handoff from waiting on a run that is never going to publish another frame.
    fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|value| value.clone())
    }
}

impl Drop for IdleGatedEncode {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().ok();
        }
    }
}

fn start_idle_gated_encode(
    args: &Args,
    preset: &ResolvedPreset,
    logo: &LogoOverlay,
    log: &mut ToolLog,
) -> Result<IdleGatedEncode, String> {
    let Some(ass) = args.ass.as_deref() else {
        return Err("an idle encode needs --ass".to_string());
    };
    let output = PathBuf::from(&args.output);
    let parent = output.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let state_path = parent.join("linear-aot.state");
    let video_path = parent.join("linear-aot-video.mp4");
    // The gated feeder reads its source through a download sidecar, because that is how it learns
    // how much of a growing file has actually been written. A finished input is the same thing with
    // nothing left to wait for, so it is described the same way and marked complete from the start.
    let input = PathBuf::from(&args.input);
    let total = std::fs::metadata(&input)
        .map_err(|e| format!("idle encode cannot size {}: {e}", input.display()))?
        .len();
    let prefix_state = parent.join("idle-encode.prefix");
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    std::fs::write(
        &prefix_state,
        format!("PNPREFIX1\n{total}\n{total}\n1\n{}\n", input.display()),
    )
    .map_err(|e| format!("idle encode cannot write {}: {e}", prefix_state.display()))?;

    let config = pnx264::linear::LinearAotConfig {
        ffmpeg: resolve_runtime_binary("ffmpeg"),
        prefix_state,
        state: state_path.clone(),
        output: video_path,
        subtitle: PathBuf::from(ass),
        cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
        busy_file: args.aot_busyfile.as_deref().map(PathBuf::from),
        lease_file: args.aot_lockfile.as_deref().map(PathBuf::from),
        job_id: args.aot_job_id.unwrap_or(0),
        compatibility: logo.compatibility(preset),
        filter: logo.apply(
            preset
                .video_filter()
                .unwrap_or_else(|| format!("ass={},format=yuv420p", pnx264::linear::SUBTITLE_TOKEN)),
        ),
        video_args: preset.video_encoder_args(),
    };
    log.line(&format!(
        "idle encode starting gated on {} (lease {}): {} bytes of {}",
        args.aot_busyfile.as_deref().unwrap_or("nothing"),
        args.aot_lockfile.as_deref().unwrap_or("nothing"),
        total,
        input.display(),
    ));
    let error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let thread_error = error.clone();
    let mut encoder_log = log.watchdog();
    let handle = std::thread::spawn(move || {
        if let Err(reason) = pnx264::linear::run_linear_aot_with_log(
            config.clone(), move |line| encoder_log.line(line),
        ) {
            if let Ok(mut slot) = thread_error.lock() {
                *slot = Some(reason);
            }
            // The handoff below is waiting on this state file and would otherwise wait forever:
            // the process it checks for liveness is this one, which is still very much alive.
            // Removing it is how a failed encode reaches the code that reports it.
            std::fs::remove_file(&config.state).ok();
        }
    });
    // The runner publishes its state before it does anything else, and the handoff refuses a run it
    // cannot see. Waiting for the file is what keeps a slow filesystem from looking like no encode.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !state_path.exists() && std::time::Instant::now() < deadline {
        if let Ok(slot) = error.lock() {
            if let Some(reason) = slot.clone() {
                return Err(reason);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(IdleGatedEncode { handle: Some(handle), error })
}

fn caramel_range(args: &Args) -> Option<FrameRange> {
    args.start_frame.zip(args.frame_count).map(|(start, frames)| FrameRange { start, frames })
}

fn caramel_fps(args: &Args) -> Option<f64> {
    match (args.fps_num, args.fps_den) {
        (Some(num), Some(den)) if num > 0 && den > 0 => Some(num as f64 / den as f64),
        _ => None,
    }
}

// What one AOT chunk encodes at: a fixed CRF, or an anchor and the scene settings the planner
// handed down. A setting that does not parse still encodes with Caramel at the defaults, since the
// chunk would otherwise be refused at reuse for having no scenes beside it.
fn aot_chunk_rate(
    args: &Args,
    preset: Option<&ResolvedPreset>,
    preset_crf: f32,
    log: &mut ToolLog,
) -> (f32, Option<pnx264::scenes::SceneCrf>) {
    match args.aot_crf {
        None => (18.0, None),
        Some(AotCrf::Fixed(crf)) => (crf, None),
        Some(AotCrf::CaramelAnalysis { anchor }) => {
            let fallback = || pnx264::scenes::SceneCrf {
                output_height: preset.and_then(ResolvedPreset::scale_height),
                ..Default::default()
            };
            let caramel = match args.aot_caramel.as_deref().map(pnx264::scenes::SceneCrf::from_arg) {
                Some(Ok(caramel)) => caramel,
                Some(Err(error)) => {
                    log.line(&format!("caramel settings ignored ({error}); deciding scenes with the defaults"));
                    fallback()
                }
                None => fallback(),
            };
            (anchor.unwrap_or(preset_crf), Some(caramel))
        }
    }
}

fn caramel_encode_context(preset: Option<&ResolvedPreset>, anchor: f32) -> caramel_kernel::EncodeContext {
    caramel_kernel::EncodeContext {
        output_height: preset.and_then(ResolvedPreset::scale_height),
        ..caramel_kernel::EncodeContext::anchored(anchor)
    }
}

// `--caramel-lab`: analyse the input, then measure scenes of it into the dataset file. The exit
// code says whether anything was added, so a caller can tell a source with nothing left to give
// from one that failed.
fn caramel_lab(args: &Args, preset: Option<&ResolvedPreset>, anchor: f32, log: &mut ToolLog) -> i32 {
    let input = Path::new(&args.input);
    let file_name = input.file_name().and_then(|name| name.to_str()).unwrap_or(&args.input).to_string();
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
    let cancel_file = args.cancelfile.as_deref().map(PathBuf::from);
    let report = match run_scene_analysis(&SceneRequest {
        input,
        range: caramel_range(args),
        fps: caramel_fps(args),
        encode: caramel_encode_context(preset, anchor),
        scenes: caramel_kernel::SceneConfig::default(),
        workers,
        decoder_threads: 0,
        cancel_file: cancel_file.clone(),
        progress: None,
        // The lab measures what the model decides, before any test encode corrects it, and makes
        // each sample's fast encode itself.
        probe: None,
        fast: None,
        model: None,
        live: None,
        scene_report: None,
    }) {
        Ok(report) => report,
        Err(error) => {
            log.line(&format!("caramel lab: analysis failed: {error}"));
            eprintln!("pnmpeg caramel lab: analysis failed: {error}");
            // On stdout too, where the research worker reads why a source gave nothing.
            println!("{}", serde_json::json!({ "error": format!("analysis failed: {error}") }));
            return 1;
        }
    };
    log.line(&summary_line(&report));
    let settings = preset.map(ResolvedPreset::x264_settings).unwrap_or_default();
    let dataset = PathBuf::from(&args.output);
    let directory = dataset.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).to_path_buf();
    let source_id = args.lab_source.clone().unwrap_or_else(|| file_name.clone());
    // The model in use says where a scene's curve is in doubt and which scenes it knows least.
    let guide = caramel_kernel::curve::active().map(ModelGuide);
    // What the rest of the dataset already holds: a scene like one of those is not new.
    let known: Vec<[f64; caramel_kernel::inputs::INPUTS]> =
        read_dataset(&directory).iter().filter(|sample| sample.source_id != source_id).map(LabSample::inputs).collect();
    // The encode's decisions, held to what the model that made them holds a raise to.
    let plan = match args.lab_verify.as_deref().map(|path| {
        let decisions = pnx264::scenes::EncodeDecisions::read(Path::new(path)).ok_or_else(|| format!("{path}: not an encode's decisions"))?;
        let model = pnx264::scenes::load_model(&decisions.model)
            .or_else(caramel_kernel::curve::active)
            .ok_or_else(|| format!("no model to hold {}'s decisions to", decisions.model))?;
        let picks = pandora_toolchain::lib::mpeg::caramel_lab::verify_picks(&decisions.records, caramel_kernel::SceneConfig::default().max_scene_frames as u64, args.lab_scenes);
        Ok::<_, String>(pandora_toolchain::lib::mpeg::caramel_lab::VerifyPlan { model: decisions.model, picks, typical: model.typical, detail: model.detail })
    }) {
        Some(Ok(plan)) => Some(plan),
        Some(Err(error)) => {
            log.line(&format!("caramel lab: {error}"));
            eprintln!("pnmpeg caramel lab: {error}");
            println!("{}", serde_json::json!({ "error": error }));
            return 1;
        }
        None => None,
    };
    if let Some(plan) = &plan {
        log.line(&format!("caramel lab: verifying {} decisions of {}", plan.picks.len(), plan.model));
    }
    let request = LabRequest {
        report: &report,
        source_id,
        series: args.lab_series.clone().unwrap_or_else(|| series_key(&file_name)),
        encoder: VerifyEncoder { preset: settings.preset, tune: settings.tune, x264_params: settings.x264_params },
        scenes: args.lab_scenes,
        ladder: args
            .lab_crfs
            .as_deref()
            .unwrap_or_default()
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter_map(|value| value.trim().parse::<f64>().ok())
            .filter(|crf| (0.0..=51.0).contains(crf))
            .collect(),
        treated: args
            .lab_deband_crfs
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter_map(|value| value.trim().parse::<f64>().ok())
            .filter(|crf| (0.0..=51.0).contains(crf))
            .collect(),
        max_points: args.lab_points,
        workers: args.lab_workers,
        // Named after the dataset file, so a lab that was killed has its clips cleared by the next
        // one for the same source, and two labs on different sources never share a directory.
        scratch: directory.join(format!(".caramel-lab-{}", dataset.file_stem().and_then(|stem| stem.to_str()).unwrap_or("scratch"))),
        dataset,
        known,
        guide: guide.as_ref().map(|guide| guide as &dyn LabGuide),
        cancel_file,
        verify: plan.as_ref(),
    };
    match run_lab(&request) {
        Ok(summary) => {
            let line = serde_json::to_string(&summary).unwrap();
            log.line(&format!("caramel lab: {line}"));
            println!("{line}");
            if summary.cancelled { 3 } else { 0 }
        }
        Err(error) => {
            log.line(&format!("caramel lab failed: {error}"));
            eprintln!("pnmpeg caramel lab failed: {error}");
            println!("{}", serde_json::json!({ "error": error }));
            1
        }
    }
}

// `--caramel-train`: fit a model to the dataset, judge it against the one in use, and install it
// when asked to and allowed to.
fn caramel_train(args: &Args, preset: Option<&ResolvedPreset>, log: &mut ToolLog) -> i32 {
    let samples = read_dataset(Path::new(&args.input));
    let samples: Vec<LabSample> = match args.train_features.as_str() {
        "opening" => samples,
        "scene" => samples.iter().filter_map(LabSample::with_scene_features).collect(),
        "paired" => samples.into_iter().filter(|sample| sample.scene_features.is_some()).collect(),
        "fast" | "fast-paired" => samples.into_iter().filter(|sample| sample.features.fast_encode.is_some()).collect(),
        other => {
            eprintln!("pnmpeg caramel train: --train-features takes opening, scene, paired, fast or fast-paired, not `{other}`");
            return 1;
        }
    };
    // With a preset named, train for its encoder settings; otherwise for the ones most of the
    // dataset was made with.
    let encoder = args.preset.as_deref().and(preset).map(|preset| {
        let settings = preset.x264_settings();
        pandora_toolchain::lib::mpeg::caramel_lab::encoder_key(&VerifyEncoder { preset: settings.preset, tune: settings.tune, x264_params: settings.x264_params })
    });
    let mut config = caramel_kernel::train::TrainConfig { seed: args.train_seed, ..Default::default() };
    if args.train_features == "fast" {
        let count = args.train_inputs.unwrap_or(caramel_kernel::inputs::INPUTS);
        config.inputs = caramel_kernel::inputs::first(count);
        if !(caramel_kernel::inputs::BASE_INPUTS + 1..=caramel_kernel::inputs::INPUTS).contains(&count) {
            eprintln!("pnmpeg caramel train: --train-inputs takes {} to {}", caramel_kernel::inputs::BASE_INPUTS + 1, caramel_kernel::inputs::INPUTS);
            return 1;
        }
    }
    if let Some(hidden) = args.train_hidden.as_deref() {
        let widths: Vec<usize> = hidden.split(',').filter_map(|width| width.trim().parse().ok()).filter(|width| (1..=512).contains(width)).collect();
        if widths.is_empty() || widths.len() > 4 {
            eprintln!("pnmpeg caramel train: --train-hidden takes one to four widths between 1 and 512, like `32,32`");
            return 1;
        }
        config.hidden = widths;
    }
    config.per_fold = args.train_networks.unwrap_or(config.per_fold);
    config.decay = args.train_decay.unwrap_or(config.decay);
    config.rate = args.train_rate.unwrap_or(config.rate);
    config.epochs = args.train_epochs.unwrap_or(config.epochs);
    let request = TrainRequest { samples: &samples, encoder, current: caramel_kernel::curve::active(), refit_targets: args.train_refit, config };
    let mut outcome = match train_dataset(&request) {
        Ok(outcome) => outcome,
        Err(error) => {
            log.line(&format!("caramel train failed: {error}"));
            eprintln!("pnmpeg caramel train failed: {error}");
            return 1;
        }
    };
    if args.output != "-" && !args.output.is_empty() {
        if let Err(error) = std::fs::write(&args.output, outcome.model.to_text()) {
            log.line(&format!("caramel train: could not write {}: {error}", args.output));
            eprintln!("pnmpeg caramel train: could not write {}: {error}", args.output);
            return 1;
        }
    }
    if let Some(path) = args.train_scenes.as_deref() {
        let lines: String = outcome.scenes.iter().map(|scene| serde_json::to_string(scene).unwrap() + "\n").collect();
        if let Err(error) = std::fs::write(path, lines) {
            log.line(&format!("caramel train: could not write {path}: {error}"));
            eprintln!("pnmpeg caramel train: could not write {path}: {error}");
            return 1;
        }
    }
    if outcome.report.accepted && args.train_install {
        match caramel_train::install(&outcome.model) {
            Ok(file) => {
                outcome.report.installed = true;
                log.line(&format!("caramel train: installed {}", file.display()));
            }
            Err(error) => {
                log.line(&format!("caramel train: install failed: {error}"));
                eprintln!("pnmpeg caramel train: install failed: {error}");
                return 1;
            }
        }
    }
    let line = serde_json::to_string(&outcome.report).unwrap();
    log.line(&format!("caramel train: {line}"));
    println!("{line}");
    if outcome.report.accepted { 0 } else { 4 }
}

// How a chunk encoder under Caramel Analysis decides scenes for this source: what its container says
// about bitrate, codec and depth. A source that cannot be probed yet — a download whose header has
// not arrived — is decided from its frames alone.
fn caramel_scene_crf(media: &Path, preset: &ResolvedPreset, anchor: f32, log: &mut ToolLog) -> pnx264::scenes::SceneCrf {
    let encode = caramel_encode_context(Some(preset), anchor);
    match probe_source(media) {
        Ok(probe) => scene_crf(&probe.context, &encode, caramel_kernel::SceneConfig::default()),
        Err(error) => {
            log.line(&format!("caramel analysis without source context: {error}"));
            pnx264::scenes::SceneCrf { output_height: encode.output_height, ..Default::default() }
        }
    }
}

// The scene CRFs for an ffmpeg x264 encode of the whole input, as x264 zones: ffmpeg cannot decide
// them as it goes, so a scene pass over the finished file runs first. A pass that fails leaves the
// encode at the preset's fixed CRF — the release still comes out, at the CRF it had before Caramel.
fn caramel_zones(args: &Args, preset: &ResolvedPreset, anchor: f32, workers: usize, log: &mut ToolLog) -> String {
    let request = SceneRequest {
        input: Path::new(&args.input),
        range: None,
        fps: None,
        encode: caramel_encode_context(Some(preset), anchor),
        scenes: caramel_kernel::SceneConfig::default(),
        workers,
        decoder_threads: if workers > 1 { 0 } else { 1 },
        cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
        progress: None,
        probe: None,
        fast: probe_encoder(preset),
        model: None,
        live: None,
        scene_report: debug_report(args),
    };
    let started = std::time::Instant::now();
    match run_scene_analysis(&request) {
        Ok(report) => {
            log.line(&summary_line(&report));
            if args.debug {
                eprintln!("{}", summary_line(&report));
            }
            log.line(&format!("caramel zones: {} bytes after {:.1}s", report.zones.len(), started.elapsed().as_secs_f64()));
            keep_caramel_decisions(args, report.model.clone(), anchor, report.source.fps, report.decisions.clone(), log);
            report.zones
        }
        Err(error) => {
            log.line(&format!("caramel analysis failed ({error}); encoding at the fixed CRF {anchor}"));
            String::new()
        }
    }
}

// The encode's scene decisions, beside its output, for the worker to keep for verification. Losing
// them costs only that encode's verification, so a failure is logged and the encode goes on.
fn keep_caramel_decisions(args: &Args, model: String, anchor: f32, fps: f64, records: Vec<pnx264::scenes::DecisionRecord>, log: &mut ToolLog) {
    if records.is_empty() {
        return;
    }
    let path = pnx264::scenes::encode_decisions_path(Path::new(&args.output));
    let scenes = records.len();
    match (pnx264::scenes::EncodeDecisions { model, anchor, fps, records }).write(&path) {
        Ok(()) => log.line(&format!("caramel decisions: {scenes} scenes kept at {}", path.display())),
        Err(error) => log.line(&format!("caramel decisions not kept: {error}")),
    }
}

// With --debug: each scene as a line on stderr, timed against the input's frame rate.
fn debug_report(args: &Args) -> Option<pnx264::scenes::SceneReport> {
    if !args.debug {
        return None;
    }
    let fps = caramel_fps(args).or_else(|| probe_source(Path::new(&args.input)).ok().map(|probe| probe.context.fps)).unwrap_or(0.0);
    Some(pnx264::scenes::SceneReport::new(move |record| eprintln!("{}", record.debug_line(fps))))
}

fn planner_encoder_config(preset: Option<&ResolvedPreset>) -> pnx264::Config {
    let settings = preset.map(ResolvedPreset::x264_settings).unwrap_or_default();
    pnx264::Config {
        crf: settings.crf.map(f32::from).unwrap_or(17.0),
        threads: std::env::var("PLAN_THREADS").ok().and_then(|value| value.parse().ok()).unwrap_or(0),
        preset: settings.preset.or_else(|| Some("fast".to_string())),
        tune: settings.tune,
        profile: settings.profile.or_else(|| Some("high".to_string())),
        level: settings.level.or_else(|| Some("4.1".to_string())),
        x264_params: settings.x264_params,
        plan_only: true,
        ..Default::default()
    }
}



fn media_bitrate_kbps(bytes: u64, media_micros: u64) -> u64 {
    if bytes == 0 || media_micros == 0 {
        return 0;
    }
    let kbps = u128::from(bytes) * 8 * 1000 / u128::from(media_micros);
    kbps.min(u128::from(u64::MAX)) as u64
}

// A frame total for the handoff to count against. The input itself is the obvious source and is
// often the one thing that cannot be read: while the speculative encoder holds the downloaded file
// open, the production bind mount stops resolving the name it was renamed to, so every probe of it
// fails and the progress the user watches has no denominator. The download worker records the count
// while that path still works, and this reads it back.
fn handoff_frame_total(input: &str, parent: &Path) -> (Option<u64>, &'static str) {
    if let Some(frames) = ffprobe_estimated_frames(input) {
        return (Some(frames), "the input header");
    }
    let recorded = std::fs::read_to_string(parent.join(TOTAL_FRAMES_SIDECAR))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|frames| *frames != 0);
    (recorded, "the download worker")
}

// How far a frame total may sit from what the speculative encoder actually produced: first for
// deciding whether the exact count is worth a full demux, then for deciding whether that count
// rejects the AOT. Container duration rounding is worth a frame either way, and so is the
// difference between emitted frames and demuxed packets; a truncated encode — the thing being
// guarded against — is short by thousands.
const TOTAL_ESTIMATE_TOLERANCE: u64 = 2;

// Where the download worker leaves the frame count of the file it just finished, beside the job's
// scratch. See `handoff_frame_total`.
const TOTAL_FRAMES_SIDECAR: &str = "total_frames";

// How many half-second attempts the post-video audio pass gets to see the input reappear.
const AUDIO_RETRY_ATTEMPTS: u32 = 20;

// How long the linear AOT state file may be missing before the handoff stops believing in it. The
// speculative encoder rewrites it roughly once a second, so anything shorter-lived than this is the
// publisher's rename window rather than a file that has actually gone away.
const MISSING_STATE_GRACE: Duration = Duration::from_secs(15);

// How long a chunked encode waits for its input's name before probing it anyway. The download
// worker renames the finished file to `input.mkv` while speculative chunk encoders may still be
// reading it, and on the production bind mount a file held open like that cannot be stat'd by its
// new name until they let go. They stop at their next frame once the foreground marker exists, so
// this is normally a second or two; the bound only keeps a name that never comes back from hanging
// the job.
const CHUNKED_INPUT_GRACE: Duration = Duration::from_secs(120);

// Waits for the input's name to resolve before a chunked encode probes it. Probing first is what
// failed the first chunked Standard encode in production: the frame total and Caramel's source
// context could not be read, and the audio probe quietly answered "unknown", which would have
// re-encoded an AAC track that should have been copied.
fn wait_for_chunked_input(args: &Args, log: &mut ToolLog) {
    let input = Path::new(&args.input);
    if input.exists() {
        return;
    }
    let directory = || input.parent().map(directory_names).unwrap_or_else(|| "unreadable".to_string());
    log.line(&format!(
        "chunked encode: {} does not resolve yet (its directory holds {}); waiting for speculative chunk encoders to release it",
        args.input,
        directory(),
    ));
    let started = std::time::Instant::now();
    while started.elapsed() < CHUNKED_INPUT_GRACE {
        if args.cancelfile.as_deref().is_some_and(|path| Path::new(path).exists()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
        if input.exists() {
            log.line(&format!("chunked encode: input resolved after {:.1}s", started.elapsed().as_secs_f64()));
            return;
        }
    }
    log.line(&format!(
        "chunked encode: input still does not resolve after {:.0}s; its directory holds {}",
        started.elapsed().as_secs_f64(),
        directory(),
    ));
}

// What a directory still holds, for a log line written at the moment something has gone missing
// from it. Names only, capped: the point is to tell an emptied directory from a wiped one.
fn directory_names(directory: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return "unreadable".to_string();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .take(12)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    if names.is_empty() {
        return "empty".to_string();
    }
    names.sort();
    names.join(",")
}

// The chunk directory an HLS run writes into, and the names it will use. The height is read off
// whatever this run is about to copy or encode, and the broker re-derives the rest of the layout
// from the playlist it finds; ffmpeg will not create the directory its segment pattern points into,
// so that happens here. An earlier attempt at the same job may have left a layout behind, and
// publishing a mix of the two would serve chunks from both encodes.
fn prepare_hls_output(
    directory: &Path,
    height_source: &str,
    height_cap: Option<u32>,
    output_codec: Option<&str>,
    name_template: &str,
) -> Result<HlsNames, String> {
    let id = random_uuid_v4().map_err(|e| format!("HLS output has no entropy: {e}"))?;
    let random = random_short_id().map_err(|e| format!("HLS output has no entropy: {e}"))?;
    // A downscaling preset is about to write fewer lines than the source it was measured on, and
    // the playlist name is what the player reads the variant's resolution off.
    let height = match (ffprobe_video_height(height_source), height_cap) {
        (Some(height), Some(cap)) => Some(height.min(cap)),
        (Some(height), None) => Some(height),
        (None, cap) => cap,
    };
    let codec = match output_codec {
        Some(codec) => codec.to_string(),
        None => ffprobe_video_codec(Path::new(height_source))
            .ok_or_else(|| format!("could not probe the HLS source codec in `{height_source}`"))?,
    };
    let segment_type = HlsSegmentType::for_video_codec(&codec)?;
    let names = HlsNames::from_template(name_template, height, &id, &random, segment_type);
    std::fs::remove_dir_all(directory).ok();
    std::fs::create_dir_all(directory.join(&names.chunk_directory))
        .map_err(|e| format!("HLS directory {} could not be created: {e}", directory.display()))?;
    Ok(names)
}

// Rewrite a preset that writes one MP4 into one that writes the HLS layout: `+faststart` belongs to
// the MP4 muxer and is refused by any other, and the output filename becomes the options that name
// the playlist and its chunks. Every preset ends in its output, which is the argument being
// replaced — the encode's, and the concat's, which is a stream copy and just as final a mux.
fn retarget_params_to_hls(
    params: &mut Vec<FfmpegParams>,
    directory: &Path,
    height_source: &str,
    height_cap: Option<u32>,
    name_template: &str,
    log: &mut ToolLog,
) -> Result<(), String> {
    let output_codec = params.iter().find_map(|param| match param {
        FfmpegParams::Cv(value) if value.as_ref() != "copy" => Some(value.to_string()),
        _ => None,
    });
    let names = prepare_hls_output(
        directory,
        height_source,
        height_cap,
        output_codec.as_deref(),
        name_template,
    )?;
    params.retain(|param| !matches!(param, FfmpegParams::Movflags));
    let output = params
        .iter()
        .position(|param| matches!(param, FfmpegParams::Output(_)))
        .ok_or("this ffmpeg preset has no output to write HLS to")?;
    params[output] = FfmpegParams::Passthrough(names.muxer_args_in(directory));
    log.line(&format!(
        "writing HLS into {}: {} pointing at {}",
        directory.display(),
        names.media,
        names.chunk_directory
    ));
    Ok(())
}

// Preserve AAC without another lossy generation and normalize other sources to AAC.
fn source_audio_encoder(codec: Option<&str>) -> &'static str {
    match codec {
        Some("aac") => "copy",
        _ => "aac",
    }
}

fn source_audio_args(encoder: &str) -> Vec<String> {
    let mut args = vec!["-c:a".into(), encoder.into()];
    if encoder == "aac" {
        args.extend(["-b:a".into(), "192k".into()]);
    }
    args
}

fn apply_source_audio_encoder(params: &mut Vec<FfmpegParams>, encoder: &'static str) {
    params.retain(|param| match param {
        FfmpegParams::Ca(_) => false,
        FfmpegParams::Ba(_) | FfmpegParams::Ar(_) | FfmpegParams::Ac(_) => encoder != "copy",
        _ => true,
    });
    // Put the selected codec after preset passthrough options, which can also set a codec.
    let output = params.iter().position(|param| matches!(param, FfmpegParams::Output(_)))
        .expect("an encode preset has an output");
    params.insert(output, FfmpegParams::Ca(Cow::Borrowed(encoder)));
}

// The passes an adopted AOT still runs after its video is done: taking the source audio, then
// muxing it beside the video. Each goes over the whole episode, and the worker's layer is rebooted
// after 160 seconds without a message — on a slow disk a ~1 GB FLAC-sourced episode outlasted that
// between them, and the job was killed with its video already encoded. So both run under ffmpeg's
// `-progress` and report it as opcode 6, `[step, done, total]`, every few seconds: what the encode
// is doing now rather than a frame counter frozen at the end of the video. The audio step counts
// seconds of the episode (as `m:ss`), the mux step counts video frames.
#[derive(Clone, Copy)]
enum FinishStep {
    Audio,
    Mux,
}

struct HandoffProgress<'a> {
    proto: &'a Protocol,
    neg: &'a str,
    frames: u64,
    media_micros: u64,
}

// The flags that make an ffmpeg run readable by `HandoffProgress::wait`; they go before its output.
const FINISH_PROGRESS_ARGS: [&str; 3] = ["-progress", "pipe:1", "-nostats"];

fn clock_text(micros: u64) -> String {
    let secs = micros / 1_000_000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

impl HandoffProgress<'_> {
    // `reached` is the step's own counter: microseconds of output for audio, frames for the mux.
    fn emit(&self, step: FinishStep, reached: u64) {
        let (name, done, total) = match step {
            // The AOT reports how long its video runs; without that the count still moves.
            FinishStep::Audio if self.media_micros == 0 => ("audio", clock_text(reached), "?".to_string()),
            FinishStep::Audio => (
                "audio",
                clock_text(reached.min(self.media_micros)),
                clock_text(self.media_micros),
            ),
            FinishStep::Mux => (
                "mux",
                reached.min(self.frames).to_string(),
                self.frames.to_string(),
            ),
        };
        println!("{}", pn_emit!(
            protocol = self.proto,
            negkey = self.neg,
            schema = [leaf, [leaf, leaf, leaf]],
            data = ["6", [name, done, total]]
        ).unwrap());
    }

    // Wait for `child`, which was started with `FINISH_PROGRESS_ARGS` and a piped stdout, reporting
    // its progress every three seconds. `None` means the job's cancel file appeared; the child has
    // been killed and reaped, and the caller cleans up its own output.
    fn wait(
        &self,
        step: FinishStep,
        child: &mut std::process::Child,
        args: &Args,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        use std::io::BufRead;
        use std::sync::atomic::{AtomicU64, Ordering};
        let reached = std::sync::Arc::new(AtomicU64::new(0));
        let reader = child.stdout.take().map(|stdout| {
            let reached = reached.clone();
            std::thread::spawn(move || {
                let key = match step {
                    FinishStep::Audio => "out_time_us=",
                    FinishStep::Mux => "frame=",
                };
                for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(value) = line.strip_prefix(key).and_then(|v| v.trim().parse::<u64>().ok()) {
                        reached.store(value, Ordering::Relaxed);
                    }
                }
            })
        });
        self.emit(step, 0);
        let mut last_emit = std::time::Instant::now();
        let status = loop {
            if args.cancelfile.as_deref().is_some_and(|path| Path::new(path).exists()) {
                child.kill().ok();
                child.wait().ok();
                return Ok(None);
            }
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            if last_emit.elapsed() >= Duration::from_secs(3) {
                self.emit(step, reached.load(Ordering::Relaxed));
                last_emit = std::time::Instant::now();
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        if let Some(reader) = reader {
            reader.join().ok();
        }
        Ok(Some(status))
    }
}

// The AOT final mux, written as HLS instead of an MP4.
fn mux_linear_aot_hls(
    video: &Path,
    audio: &Path,
    directory: &Path,
    mux_errors: &Path,
    name_template: &str,
    progress: &HandoffProgress,
    args: &Args,
    log: &mut ToolLog,
) -> Result<String, String> {
    let names = prepare_hls_output(
        directory,
        &video.display().to_string(),
        None,
        None,
        name_template,
    )?;
    let mut child = Command::new(resolve_runtime_binary("ffmpeg"))
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-i"])
        .arg(audio)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-y"])
        .args(FINISH_PROGRESS_ARGS)
        .args(names.muxer_args_in(directory))
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(mux_errors).map(Stdio::from).unwrap_or_else(|_| Stdio::null()))
        .spawn()
        .map_err(|e| format!("spawn linear AOT HLS mux: {e}"))?;
    let Some(status) = progress.wait(FinishStep::Mux, &mut child, args)? else {
        std::fs::remove_dir_all(directory).ok();
        return Err("cancelled".to_string());
    };
    if !status.success() {
        std::fs::remove_dir_all(directory).ok();
        return Err(format!(
            "linear AOT HLS mux failed: {}; ffmpeg said: {}",
            exit_reason(&status),
            tail_line(mux_errors, 3)
        ));
    }
    log.line(&format!(
        "linear AOT muxed HLS into {}: {} pointing at {}",
        directory.display(),
        names.media,
        names.chunk_directory
    ));
    Ok(directory.join(&names.media).display().to_string())
}

fn finish_linear_aot(
    args: &Args,
    preset: &ResolvedPreset,
    audio_index: &str,
    logo: &LogoOverlay,
    proto: &Protocol,
    neg: &str,
    log: &mut ToolLog,
) -> Result<bool, String> {
    let output = PathBuf::from(&args.output);
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let state_path = parent.join("linear-aot.state");
    let aot_video = parent.join("linear-aot-video.mp4");
    let initial = match pnx264::linear::LinearAotState::read(&state_path) {
        Ok(state) => state,
        Err(e) => {
            // Every Standard/PseudoLossless/Dummy encode passes through here, most of them with no
            // speculation to adopt. Saying so is what separates "AOT was never started for this
            // job" from "AOT ran and its handoff was refused".
            log.line(&format!(
                "no linear AOT handoff at {} ({e}); encoding linearly from the start",
                state_path.display()
            ));
            return Ok(false);
        }
    };
    log.line(&format!(
        "linear AOT handoff found: complete={} pid={} job={} frames={} bytes={} {}",
        initial.complete, initial.pid, initial.job_id, initial.frames, initial.bytes, memory_line()
    ));
    let wanted = logo.compatibility(preset);
    if initial.compatibility != wanted {
        // The compatibility string is separated by a control character so that an argument
        // containing a space cannot forge a boundary in it. That makes it unreadable in a log, and
        // this line is the one place a person reads it, so it is spaced out again here.
        let readable = |value: &str| value.replace('\u{1f}', " ");
        log.line(&format!(
            "linear AOT is incompatible (speculated {:?}, this encode wants {:?}); using established linear encode",
            readable(&initial.compatibility), readable(&wanted)
        ));
        std::fs::remove_file(&state_path).ok();
        std::fs::remove_file(&aot_video).ok();
        return Ok(false);
    }
    if !initial.complete && !initial.process_alive() {
        // The speculative encoder died before it could finish and before this process arrived.
        // Nothing in it writes a message on the way out, so this line and the memory reading beside
        // it are the only evidence that will exist afterwards.
        log.line(&format!(
            "linear AOT process {} is gone with {} frames and {} bytes encoded and its state still incomplete; using established linear encode — {}",
            initial.pid, initial.frames, initial.bytes, memory_line()
        ));
        std::fs::remove_file(&state_path).ok();
        std::fs::remove_file(&aot_video).ok();
        return Ok(false);
    }

    let scratch = parent.join("pnmpeg-linear-aot");
    std::fs::remove_dir_all(&scratch).ok();
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    let audio = scratch.join("audio.mp4");
    // Keep ffmpeg diagnostics until success and include their tails in any failure.
    let audio_errors = scratch.join("audio.stderr.log");
    let mux_errors = scratch.join("mux.stderr.log");
    let input_path = Path::new(&args.input);
    log.line(&format!(
        "adopting linear AOT: waiting for video encoder {} to finish before taking audio stream {} from {} (exists={}); torrent dir holds {}",
        initial.pid,
        audio_index,
        args.input,
        input_path.exists(),
        input_path
            .parent()
            .map(directory_names)
            .unwrap_or_else(|| "unreadable".to_string()),
    ));
    // The frame total used to come from `ffprobe -count_packets`, a full demux of the input, run on
    // a thread for the whole handoff. That competed with the speculative encoder for reads
    // from the bind mount for the length of an encode, and it still did not finish in time to report a
    // total. The container header answers the same question in two metadata reads. The exact count
    // is now only paid for at the end, and only if this disagrees with what the AOT produced.
    let (estimate, estimate_source) = handoff_frame_total(&args.input, parent);
    let mut total = estimate.unwrap_or(0);
    let mut total_is_estimate = total != 0;
    if total_is_estimate {
        log.line(&format!("linear AOT handoff expecting {total} frames, from {estimate_source}"));
    } else {
        log.line("linear AOT handoff has no frame total to report: neither the input nor a recorded count could be read");
    }
    let wait_started = std::time::Instant::now();
    let initial_frames = initial.frames;
    let mut last_emit = None;
    // Sampled on every tick because /proc/<pid> is gone the instant the process is, and the size it
    // had reached is the whole question when the kernel is the one that ended it.
    let mut last_rss: Option<u64> = None;
    let mut last_frames = initial_frames;
    let mut missing_since: Option<std::time::Instant> = None;
    let mut reported_missing = false;
    let completed = loop {
        if args.cancelfile.as_deref().is_some_and(|path| Path::new(path).exists()) {
            std::fs::remove_dir_all(&scratch).ok();
            return Err("cancelled".to_string());
        }
        let state = match pnx264::linear::LinearAotState::read(&state_path) {
            Ok(state) => {
                missing_since = None;
                state
            }
            Err(e) => {
                // The speculative encoder republishes this file about once a second by renaming a
                // temporary over it. `DB` is a bind mount in production, where that rename is not
                // atomic: the path goes briefly absent, and a poll landing in that window used to
                // end an encode that was running perfectly — at 2.9s, 58s, 177s, 337s into four
                // different jobs, with the publisher happily writing the same file for another
                // quarter of an hour afterwards. An absence only means something if it lasts.
                let waiting = *missing_since.get_or_insert(std::time::Instant::now());
                let planner_alive = initial.process_alive();
                if planner_alive && waiting.elapsed() < MISSING_STATE_GRACE {
                    if !reported_missing {
                        log.line(&format!(
                            "linear AOT state momentarily unreadable at {} frames ({e}); waiting for it to come back",
                            last_frames
                        ));
                        reported_missing = true;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                // Gone for good. Which of the two causes it was — one deleted file, or the job's
                // whole scratch directory pulled out from under the encode — is only readable in
                // this moment, so say what still exists while it can still be seen.
                let job_dir = parent.parent().unwrap_or(parent);
                log.line(&format!(
                    "linear AOT handoff lost its state after {} frames: {e} — absent for {:.1}s, planner {} alive, scratch {} exists={}, job dir {} exists={}, siblings={}",
                    last_frames,
                    waiting.elapsed().as_secs_f64(),
                    if planner_alive { "still" } else { "no longer" },
                    parent.display(),
                    parent.exists(),
                    job_dir.display(),
                    job_dir.exists(),
                    directory_names(job_dir),
                ));
                std::fs::remove_dir_all(&scratch).ok();
                if !planner_alive {
                    // There is nothing left to adopt, but the episode is not lost: the ordinary
                    // linear encode below still produces it.
                    std::fs::remove_file(&state_path).ok();
                    std::fs::remove_file(&aot_video).ok();
                    return Ok(false);
                }
                return Err(format!("read linear AOT handoff: {e}"));
            }
        };
        if state.compatibility != initial.compatibility {
            std::fs::remove_dir_all(&scratch).ok();
            return Err("linear AOT compatibility changed during handoff".to_string());
        }
        let now = std::time::Instant::now();
        if last_emit.is_none_or(|last: std::time::Instant| now.duration_since(last) >= Duration::from_secs(5)) {
            let fps = (state.frames.saturating_sub(initial_frames) as f64
                / wait_started.elapsed().as_secs_f64().max(0.001)).round() as u64;
            let bitrate = media_bitrate_kbps(state.bytes, state.media_micros);
            let fps_value = fps.to_string();
            let frame_value = state.frames.to_string();
            let total_value = total.to_string();
            let bitrate_value = bitrate.to_string();
            println!("{}", pn_emit!(
                protocol = proto,
                negkey = neg,
                schema = [leaf, [leaf, leaf, leaf, leaf]],
                data = ["0", [fps_value, frame_value, total_value, bitrate_value]]
            ).unwrap());
            last_rss = process_rss_mib(state.pid).or(last_rss);
            log.line(&format!(
                "linear AOT handoff waiting: frames={} total={} fps={} bytes={} aot_rss={} {}",
                state.frames,
                if total == 0 {
                    "counting".to_string()
                } else if total_is_estimate {
                    format!("~{total}")
                } else {
                    total.to_string()
                },
                fps,
                state.bytes,
                last_rss.map(|mib| format!("{mib}MiB")).unwrap_or_else(|| "unknown".to_string()),
                memory_line(),
            ));
            last_emit = Some(now);
        }
        last_frames = state.frames;
        if state.complete {
            break state;
        }
        if !state.process_alive() {
            // The same silent death as above, except this process watched it happen: report the
            // frames it had reached and the last size it was seen at before falling back.
            log.line(&format!(
                "linear AOT process {} vanished after {} frames ({} of them since this handoff began), last seen at {}; falling back to the linear encode — {}",
                state.pid,
                state.frames,
                state.frames.saturating_sub(initial_frames),
                last_rss.map(|mib| format!("{mib}MiB RSS")).unwrap_or_else(|| "an unknown size".to_string()),
                memory_line(),
            ));
            std::fs::remove_dir_all(&scratch).ok();
            std::fs::remove_file(&state_path).ok();
            std::fs::remove_file(&aot_video).ok();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // Either the header told us nothing, or what the AOT produced is not what it implied — the one
    // case the exact count exists to catch. Nothing else is reading the input now, so asking costs
    // a read rather than a fight for the disk, and in the ordinary case it is never asked at all.
    if total == 0 || completed.frames.abs_diff(total) > TOTAL_ESTIMATE_TOLERANCE {
        let counted = log.step("ffprobe -count_packets to verify the AOT frame count", || {
            ffprobe_frame(&args.input)
        });
        if let Some(counted) = counted.filter(|counted| *counted != 0) {
            total = counted;
            total_is_estimate = false;
        }
    }
    log.line(&format!(
        "linear AOT reported complete: {} frames, {} bytes, {} expected ({}), {:.1}s waiting",
        completed.frames,
        completed.bytes,
        total,
        if total_is_estimate { estimate_source } else { "counted" },
        wait_started.elapsed().as_secs_f64()
    ));
    // The two numbers count different things and are allowed to disagree slightly: the AOT counts
    // what x264 emitted decoding a pipe through the filter graph, while the count is demuxed video
    // packets in the finished file, and a CFR-normalising graph on a non-seekable input can emit a
    // frame past the last packet. One job was thrown away for encoding 4496 of 4495 frames after
    // running to completion. The truncated encode this guards against is short by thousands, which
    // the tolerance still catches. When it does catch one, fall back to the linear encode instead
    // of failing the job: an AOT whose length cannot be trusted is a reason to re-encode this one
    // file, and that is the encode the job was going to do anyway.
    if !total_is_estimate && total != 0 && completed.frames.abs_diff(total) > TOTAL_ESTIMATE_TOLERANCE {
        log.line(&format!(
            "linear AOT encoded {} of the {} frames ffprobe counted in {}; falling back to the linear encode",
            completed.frames, total, args.input
        ));
        std::fs::remove_dir_all(&scratch).ok();
        std::fs::remove_file(&state_path).ok();
        std::fs::remove_file(&aot_video).ok();
        return Ok(false);
    }
    // From here on nothing reads the AOT's state; the worker hears the audio pass and the mux.
    let finished = HandoffProgress {
        proto,
        neg,
        frames: completed.frames,
        media_micros: completed.media_micros,
    };
    finished.emit(FinishStep::Audio, 0);
    // The downloader has completed before this invocation, and the video-only AOT has
    // now closed its source. Wait out the bind-mount rename window before opening audio.
    for _ in 0..AUDIO_RETRY_ATTEMPTS {
        if args.cancelfile.as_deref().is_some_and(|path| Path::new(path).exists()) {
            return Err("cancelled".to_string());
        }
        if input_path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if !input_path.exists() {
        return Err(format!(
            "linear AOT audio has no input: {} still does not resolve; its directory holds {}",
            args.input,
            input_path.parent().map(directory_names).unwrap_or_else(|| "unreadable".to_string()),
        ));
    }
    // Resolve language again now that the source can be opened by name.
    let selected_audio = args.lang.as_deref()
        .and_then(|lang| ffprobe_lang(&args.input, lang))
        .map(|index| index.to_string());
    let audio_index = selected_audio.as_deref().unwrap_or(audio_index);
    let codec = ffprobe_audio_codec(&args.input, audio_index);
    let audio_encoder = source_audio_encoder(codec.as_deref());
    log.line(&format!(
        "linear AOT video complete; taking source audio stream {audio_index} (codec={}, encoder={audio_encoder})",
        codec.as_deref().unwrap_or("unknown"),
    ));
    let mut audio_child = Command::new(resolve_runtime_binary("ffmpeg"))
        .args(["-v", "error", "-i", &args.input, "-map", &format!("0:{audio_index}"), "-vn"])
        .args(source_audio_args(audio_encoder))
        .args(FINISH_PROGRESS_ARGS)
        .arg("-y")
        .arg(&audio)
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&audio_errors).map(Stdio::from).unwrap_or_else(|_| Stdio::null()))
        .spawn()
        .map_err(|e| format!("spawn linear AOT audio pass: {e}"))?;
    let Some(audio_status) = finished.wait(FinishStep::Audio, &mut audio_child, args)? else {
        std::fs::remove_dir_all(&scratch).ok();
        return Err("cancelled".to_string());
    };
    if !audio_status.success() {
        return Err(format!(
            "linear AOT audio pass failed: {}; ffmpeg said: {}",
            exit_reason(&audio_status), tail_line(&audio_errors, 3),
        ));
    }
    // A job whose server publishes HLS and nothing else has no use for the MP4 this would
    // otherwise write: the broker would only take it apart again into the same chunks. Mux the
    // finished video and its source audio track straight into the layout the broker publishes instead.
    let destination = match args.hls.as_deref() {
        Some(directory) => {
            mux_linear_aot_hls(
                &aot_video,
                &audio,
                Path::new(directory),
                &mux_errors,
                args.hls_name_template(),
                &finished,
                args,
                log,
            )?
        }
        None => {
            let mut mux_child = Command::new(resolve_runtime_binary("ffmpeg"))
                .args(["-v", "error", "-i"])
                .arg(&aot_video)
                .args(["-i"])
                .arg(&audio)
                .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-movflags", "+faststart", "-y"])
                .args(video_metadata_args())
                .args(FINISH_PROGRESS_ARGS)
                .arg(&output)
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&mux_errors).map(Stdio::from).unwrap_or_else(|_| Stdio::null()))
                .spawn()
                .map_err(|e| format!("spawn linear AOT final mux: {e}"))?;
            let Some(mux_status) = finished.wait(FinishStep::Mux, &mut mux_child, args)? else {
                std::fs::remove_file(&output).ok();
                std::fs::remove_dir_all(&scratch).ok();
                return Err("cancelled".to_string());
            };
            if !mux_status.success() {
                return Err(format!(
                    "linear AOT final mux failed: {}; ffmpeg said: {}",
                    exit_reason(&mux_status),
                    tail_line(&mux_errors, 3)
                ));
            }
            output.display().to_string()
        }
    };
    log.line(&format!(
        "linear AOT handoff complete: {} frames, {} bytes muxed to {}",
        completed.frames,
        completed.bytes,
        destination
    ));
    // Only an adopted, successfully muxed AOT contributes to encode metrics.
    let (ahead_frames, ahead_millis) = completed.download_metrics(&parent.join("linear-aot.download"));
    if let Err(error) = std::fs::write(parent.join("linear-aot.metrics"), format!("{} {} {} {}", ahead_frames, completed.started_unix_millis, ahead_millis, completed.frames)) {
        eprintln!("pnmpeg: could not record adopted AOT metrics: {error}");
    }
    std::fs::remove_file(&aot_video).ok();
    std::fs::remove_file(&state_path).ok();
    std::fs::remove_dir_all(&scratch).ok();
    Ok(true)
}

fn emit_extract_failure(proto: &Protocol, neg: &str) {
    println!(
        "{}",
        pn_emit!(
            protocol = proto,
            negkey = neg,
            schema = [leaf, leaf],
            data = ["2", "ERROR"]
        )
        .unwrap()
    );
}

// The canonical name behind whichever way a preset was asked for. The boolean flags predate
// `--preset` and stay: they are how the encode worker has always spelled its choice, and how a
// standalone run is written by hand.
fn selected_preset(args: &Args) -> Option<String> {
    if let Some(name) = args.preset.as_deref() {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_ascii_lowercase());
        }
    }
    let name = if args.gpu {
        "gpu"
    } else if args.x264 {
        "standard"
    } else if args.pseudolossless {
        "pseudolossless"
    } else if args.veryslow {
        "veryslow"
    } else if args.p720 {
        "720p"
    } else if args.p480 {
        "480p"
    } else if args.dummy {
        "dummy"
    } else {
        return None;
    };
    Some(name.to_string())
}

// The preset this run encodes with, or None for a run that encodes nothing of its own — a concat
// or a legacy concat, which stitch an intro and/or an outro onto a file that has already been
// encoded.
//
// One function, because every decision downstream has to be made about the same preset: the ffmpeg
// parameters, the settings the ahead-of-time encoder drives libx264 with, whether it may encode
// ahead at all, and the height the output is named after. When those were four separate readings
// of the same boolean flags, `--preset standard` and `--x264` selected the same parameters and
// disagreed about everything else.
//
// An unknown name is fatal rather than silently standard: the caller asked for particular settings,
// and encoding at different ones is a release that has to be made again.
fn active_preset(args: &Args) -> Option<ResolvedPreset> {
    let name = if args.gpu
        || args.x264
        || args.pseudolossless
        || args.veryslow
        || args.p720
        || args.p480
    {
        selected_preset(args)
    } else if args.concat || args.legacyconcat {
        // A preset flag still wins over concat, exactly as it did when this was a chain of
        // `else if`s; without one, a concat is not an encode and has no preset.
        None
    } else {
        Some(selected_preset(args).unwrap_or_else(|| "standard".to_string()))
    }?;
    match resolve_preset(&name) {
        Some(resolved) => Some(resolved),
        None => panic!("Unknown preset `{}`.", name),
    }
}

#[tokio::main]
async fn main() {
    if pandora_toolchain::pnworker::link::binaries::print_binary_info_if_requested() { return; }
    let args = Args::parse();
    // Opened before anything else runs: everything below this line used to be invisible, because
    // the --logfile transcript is only created once ffmpeg itself starts.
    let mut log = ToolLog::beside(args.logfile.as_deref());
    log.line(&format!(
        "pnmpeg start input={} output={} ass={:?} lang={:?} intro_dir={:?} outro_dir={:?} candidates={}",
        args.input, args.output, args.ass, args.lang, args.intro_dir, args.outro_dir, args.candidate.len()
    ));
    log.line(&format!(
        "mode preset={:?} concat={} legacyconcat={} joinconcat={} joinass={} studio={} extractsubs={}",
        selected_preset(&args),
        args.concat, args.legacyconcat, args.joinconcat, args.joinass, args.studio, args.extractsubs
    ));
    // Resolved once, here, because four separate decisions depend on it: the ffmpeg parameters,
    // the AOT encoder's settings, whether AOT may run at all, and the height the output is named
    // after. Asking the flags for any of those means a preset reached by `--preset` answers
    // differently from the same preset reached by its flag.
    let selected = if args.gpu { 1 } else { 0 }
        + if args.x264 { 1 } else { 0 }
        + if args.pseudolossless { 1 } else { 0 }
        + if args.veryslow { 1 } else { 0 }
        + if args.p720 { 1 } else { 0 }
        + if args.p480 { 1 } else { 0 }
        + if args.dummy { 1 } else { 0 }
        + if args.preset.is_some() { 1 } else { 0 };
    if selected > 1 {
        panic!("You must use one preset at a time.");
    }
    let mut active_preset = active_preset(&args);
    if args.debug {
        if let Some(preset) = active_preset.as_mut().filter(|preset| preset.encodes_with_x264()) {
            preset.crf_mode = pandora_toolchain::lib::mpeg::preset::CrfMode::CaramelAnalysis;
        }
    }
    let active_preset = active_preset;
    // Resolved once, here, because every encode path burns it in and they all have to agree: the
    // speculative prefix, the chunk encoders, and the foreground encode each produce part of one
    // video. Nothing is probed unless a percentage width was asked for, and a run with no `--logo`
    // does no work at all.
    let logo = LogoOverlay::resolve(&args, active_preset.as_ref(), &mut log);
    if let Some(preset) = &active_preset {
        log.line(&format!(
            "preset {} ({}, {})",
            preset.name,
            preset.hardware.label(),
            if preset.from_file { "from file" } else { "built in" },
        ));
    }
    let x264_config = planner_encoder_config(active_preset.as_ref());
    // Every encode on this machine decides scenes with the model that was installed last.
    if let Some(path) = args.caramel_model_file.as_deref().filter(|_| !args.caramel_report) {
        match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|text| caramel_kernel::curve::Model::from_text(&text).map_err(|e| e.to_string())) {
            Ok(model) => caramel_train::pin(std::sync::Arc::new(model)),
            Err(error) => {
                eprintln!("pnmpeg: {path}: {error}");
                std::process::exit(1);
            }
        }
    }
    let caramel_model = caramel_train::activate();
    if args.debug {
        match active_preset.as_ref() {
            Some(preset) if preset.caramel_analysis() => match pnx264::scenes::active_gain() {
                // The gain controller has turned this model's raises down from the trained gain.
                Some(gain) => eprintln!("Caramel: model {caramel_model} at gain {gain:.3}, anchor CRF {}", x264_config.crf),
                None => eprintln!("Caramel: model {caramel_model}, anchor CRF {}", x264_config.crf),
            },
            _ => eprintln!("Caramel: this preset does not encode with x264, so --debug has no scenes to show"),
        }
    }
    if active_preset.as_ref().is_some_and(|preset| preset.caramel_analysis()) || args.caramel_lab || args.caramel_report || args.caramel_train {
        log.line(&format!("caramel model {caramel_model}"));
    }
    if args.caramel_train {
        std::process::exit(caramel_train(&args, active_preset.as_ref(), &mut log));
    }
    if args.caramel_lab {
        std::process::exit(caramel_lab(&args, active_preset.as_ref(), x264_config.crf, &mut log));
    }
    if args.caramel_backfill {
        let input = Path::new(&args.input);
        let source_id = args.lab_source.clone().unwrap_or_else(|| input.file_name().and_then(|name| name.to_str()).unwrap_or(&args.input).to_string());
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
        match pandora_toolchain::lib::mpeg::caramel_lab::backfill_scene_features(Path::new(&args.output), input, &source_id, workers) {
            Ok(summary) => {
                log.line(&format!("caramel backfill: {}", serde_json::to_string(&summary).unwrap()));
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
                std::process::exit(if summary.failed > 0 { 1 } else { 0 });
            }
            Err(error) => {
                eprintln!("pnmpeg caramel backfill failed: {error}");
                std::process::exit(1);
            }
        }
    }
    if args.caramel_report {
        let model = match args.caramel_model_file.as_deref().map(|path| {
            std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}")).and_then(|text| caramel_kernel::curve::Model::from_text(&text).map_err(|e| format!("{path}: {e}")))
        }) {
            Some(Ok(model)) => Some(std::sync::Arc::new(model)),
            Some(Err(error)) => {
                eprintln!("pnmpeg caramel report: {error}");
                std::process::exit(1);
            }
            None => None,
        };
        let anchor = match args.aot_crf {
            Some(AotCrf::Fixed(crf)) | Some(AotCrf::CaramelAnalysis { anchor: Some(crf) }) => crf,
            _ => x264_config.crf,
        };
        let request = SceneRequest {
            input: Path::new(&args.input),
            range: caramel_range(&args),
            fps: caramel_fps(&args),
            encode: caramel_encode_context(active_preset.as_ref(), anchor),
            scenes: caramel_kernel::SceneConfig::default(),
            workers: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8),
            decoder_threads: 0,
            cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
            progress: None,
            probe: if args.caramel_probe { active_preset.as_ref().and_then(probe_encoder) } else { None },
            fast: active_preset.as_ref().and_then(probe_encoder),
            model,
            live: None,
            scene_report: debug_report(&args),
        };
        match run_scene_analysis(&request) {
            Ok(mut report) => {
                log.line(&summary_line(&report));
                if let Some(list) = args.caramel_verify.as_deref() {
                    let compare_crfs: Vec<f32> = list
                        .split(|c: char| c == ',' || c.is_whitespace())
                        .filter_map(|value| value.trim().parse().ok())
                        .collect();
                    let settings = active_preset.as_ref().map(ResolvedPreset::x264_settings).unwrap_or_default();
                    let output = PathBuf::from(&args.output);
                    let scratch = output
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty() && args.output != "-")
                        .unwrap_or_else(|| Path::new("."))
                        .join(format!(".caramel-verify-{}", std::process::id()));
                    // `spread` among the CRFs asks for scenes at even steps through the video rather
                    // than the ones the model moved, and for more of them: that is a ground-truth
                    // run, not a spot check.
                    let spread = list.split(|c: char| c == ',' || c.is_whitespace()).any(|word| word.trim() == "spread");
                    let verify = VerifyRequest {
                        compare_crfs,
                        clip_seconds: 4.0,
                        max_scenes: if spread { 24 } else { 6 },
                        sample: if spread { VerifySample::Spread } else { VerifySample::Moved },
                        encoder: VerifyEncoder {
                            preset: settings.preset,
                            tune: settings.tune,
                            x264_params: settings.x264_params,
                        },
                        scratch,
                        cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
                    };
                    match run_verification(&report, &verify) {
                        Ok(result) => report.verify = Some(result),
                        Err(error) => report.verify_error = Some(error),
                    }
                }
                let json = serde_json::to_string_pretty(&report).unwrap();
                if args.output == "-" {
                    println!("{json}");
                } else if let Err(error) = std::fs::write(&args.output, json + "\n") {
                    eprintln!("pnmpeg: cannot write {}: {error}", args.output);
                    std::process::exit(1);
                }
                return;
            }
            Err(error) => {
                log.line(&format!("caramel analysis failed: {error}"));
                eprintln!("pnmpeg caramel analysis failed: {error}");
                std::process::exit(1);
            }
        }
    }
    harvest_source_fonts(&args, &mut log);
    if args.linear_prefix {
        let Some(job_id) = args.aot_job_id else {
            eprintln!("pnmpeg: --aot-job-id is required with --linear-prefix");
            std::process::exit(2);
        };
        let Some(ass) = args.ass.as_deref() else {
            eprintln!("pnmpeg: --ass is required with --linear-prefix");
            std::process::exit(2);
        };
        let Some(preset) = active_preset.as_ref() else {
            eprintln!("pnmpeg: --linear-prefix needs a preset to encode with");
            std::process::exit(2);
        };
        let output = PathBuf::from(&args.output);
        let compatibility = logo.compatibility(preset);
        let state_path = output
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("linear-aot.state");
        log.line(&format!(
            "linear AOT planner start: job={} pid={} output={} {}",
            job_id,
            std::process::id(),
            output.display(),
            memory_line()
        ));
        // The planner spends its whole life inside one blocking call, and when the kernel kills it
        // there it writes nothing. A watchdog on a second handle to the same transcript leaves a
        // trail of frame counts and resident sizes, so a log that simply stops still says how big
        // this process had grown and what the host had left at that moment.
        let watchdog_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let stop = watchdog_stop.clone();
            let mut watchdog_log = log.watchdog();
            let state_path = state_path.clone();
            std::thread::spawn(move || {
                let pid = std::process::id();
                let mut next = std::time::Instant::now() + Duration::from_secs(15);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    if std::time::Instant::now() < next {
                        continue;
                    }
                    next = std::time::Instant::now() + Duration::from_secs(15);
                    let progress = pnx264::linear::LinearAotState::read(&state_path)
                        .map(|state| format!("frames={} bytes={}", state.frames, state.bytes))
                        .unwrap_or_else(|e| format!("state unreadable ({e})"));
                    watchdog_log.line(&format!(
                        "linear AOT planner alive: {} rss={} {}",
                        progress,
                        process_rss_mib(pid)
                            .map(|mib| format!("{mib}MiB"))
                            .unwrap_or_else(|| "unknown".to_string()),
                        memory_line(),
                    ));
                }
            })
        };
        let mut encoder_log = log.watchdog();
        let result = pnx264::linear::run_linear_aot_with_log(pnx264::linear::LinearAotConfig {
            ffmpeg: resolve_runtime_binary("ffmpeg"),
            prefix_state: PathBuf::from(&args.input),
            state: state_path,
            output,
            subtitle: PathBuf::from(ass),
            cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
            busy_file: args.aot_busyfile.as_deref().map(PathBuf::from),
            lease_file: args.aot_lockfile.as_deref().map(PathBuf::from),
            job_id,
            compatibility,
            filter: logo.apply(
                preset
                    .video_filter()
                    .unwrap_or_else(|| format!("ass={},format=yuv420p", pnx264::linear::SUBTITLE_TOKEN)),
            ),
            video_args: preset.video_encoder_args(),
        }, move |line| encoder_log.line(line));
        watchdog_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        watchdog.join().ok();
        match result {
            Ok(summary) => {
                log.line(&format!(
                    "linear AOT complete: {} frames, {} bytes, {}",
                    summary.frames,
                    summary.bytes,
                    memory_line()
                ));
                return;
            }
            Err(error) => {
                log.line(&format!("linear AOT failed: {error} — {}", memory_line()));
                eprintln!("pnmpeg linear AOT failed: {error}");
                std::process::exit(1);
            }
        }
    }
    if args.aot_chunk {
        let required = |value: Option<u64>, name: &str| {
            value.unwrap_or_else(|| {
                eprintln!("pnmpeg: {name} is required with --aot-chunk");
                std::process::exit(2);
            })
        };
        let required_u32 = |value: Option<u32>, name: &str| required(value.map(u64::from), name) as u32;
        let Some(ass) = args.ass.as_deref() else {
            eprintln!("pnmpeg: --ass is required with --aot-chunk");
            std::process::exit(2);
        };
        let Some(stop_file) = args.aot_stopfile.as_deref() else {
            eprintln!("pnmpeg: --aot-stopfile is required with --aot-chunk");
            std::process::exit(2);
        };
        let (crf, caramel) = aot_chunk_rate(&args, active_preset.as_ref(), x264_config.crf, &mut log);
        let encoder = pnx264::Config {
            crf,
            caramel,
            threads: 1,
            preset: args.aot_preset.clone(),
            tune: args.aot_tune.clone(),
            profile: args.aot_profile.clone(),
            level: args.aot_level.clone(),
            x264_params: args.aot_x264_params.clone(),
            plan_only: false,
            ..Default::default()
        };
        let result = pnx264::parallel::encode_aot_chunk(pnx264::parallel::AotChunkConfig {
            ffmpeg: resolve_runtime_binary("ffmpeg"),
            input: PathBuf::from(&args.input),
            output: PathBuf::from(&args.output),
            subtitle: PathBuf::from(ass),
            filter: logo.apply(chunk_base_filter(active_preset.as_ref())),
            cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
            stop_file: PathBuf::from(stop_file),
            busy_file: args.aot_busyfile.as_deref().map(PathBuf::from),
            width: required_u32(args.video_width, "--video-width"),
            height: required_u32(args.video_height, "--video-height"),
            fps_num: required_u32(args.fps_num, "--fps-num"),
            fps_den: required_u32(args.fps_den, "--fps-den"),
            start: required(args.start_frame, "--start-frame"),
            frames: required(args.frame_count, "--frame-count"),
            encoder,
        });
        if let Err(error) = result {
            log.line(&format!("AOT chunk failed: {error} — {}", memory_line()));
            eprintln!("pnmpeg AOT chunk failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    if args.plan_prefix {
        let Some(ass) = args.ass.as_deref() else {
            eprintln!("pnmpeg: --ass is required with --plan-prefix");
            std::process::exit(2);
        };
        // Every AOT chunk decides its scenes from this one reading of the source, taken while the
        // download's header is all there may be of it.
        let mut planner_encoder = x264_config.clone();
        if let Some(preset) = active_preset.as_ref().filter(|preset| preset.caramel_analysis()) {
            let media = pnx264::prefix::PrefixState::read(Path::new(&args.input)).map(|state| state.source);
            planner_encoder.caramel = Some(match media {
                Ok(media) => caramel_scene_crf(&media, preset, x264_config.crf, &mut log),
                Err(_) => pnx264::scenes::SceneCrf { output_height: preset.scale_height(), ..Default::default() },
            });
        }
        let result = pnx264::planner::run_prefix_planner(pnx264::planner::PrefixPlannerConfig {
            ffmpeg: resolve_runtime_binary("ffmpeg"),
            executable: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pnmpeg")),
            prefix_state: PathBuf::from(&args.input),
            output: PathBuf::from(&args.output),
            subtitle: PathBuf::from(ass),
            cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
            busy_file: args.aot_busyfile.as_deref().map(PathBuf::from),
            lease_file: args.aot_lockfile.as_deref().map(PathBuf::from),
            workers: std::env::var("PN_PARALLEL_WORKERS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| std::thread::available_parallelism().map(|value| value.get()).unwrap_or(1)),
            encoder: planner_encoder,
        });
        match result {
            Ok(summary) => {
                log.line(&format!(
                    "prefix plan complete: {}/{} frames, {} IDRs, {} bytes, {} AOT chunks launched",
                    summary.planned, summary.submitted, summary.idrs, summary.source_bytes,
                    summary.aot_chunks,
                ));
                return;
            }
            Err(e) => {
                log.line(&format!("prefix plan failed: {e} — {}", memory_line()));
                eprintln!("pnmpeg prefix planner failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let mut proto = Protocol::new(vec![1]);
    let neg = proto.request(ToolInfo { tool: match args.negotiator {
                        Some(ref negotiator) => negotiator,
                        None => "PNmpeg",
                    }, build: match args.negver {
                        Some(ref negver) => negver,
                        None => "0.1.1",
                    }, proto: 1 },
                  ToolInfo { tool: "PNmpeg", build: "0.1.1", proto: 1 },
                  match args.negkey.as_ref() {
                      Some(key) => key.clone(),
                      None => "PNmpegCLI".to_string(),
                  });

    let encoder = FFmpeg::new();

    // Extraction reads the container and writes sidecar files; it shares nothing
    // with the encode pipeline below, so it answers and exits on its own.
    if args.extractsubs {
        let input = PathBuf::from(&args.input);
        let output_dir = PathBuf::from(&args.output);
        if let Err(e) = tokio::fs::create_dir_all(&output_dir).await {
            eprintln!("[pnmpeg] subtitle output directory failed: {e}");
            emit_extract_failure(&proto, &neg);
            std::process::exit(1);
        }
        let streams = log.step("ffprobe subtitle streams", || ffprobe_subtitle_streams(&input));
        log.line(&format!("{} subtitle stream(s) found", streams.len()));
        for stream in &streams {
            let outcome = extract_subtitle(&input, &output_dir, stream);
            let (path, detail) = match &outcome {
                ExtractOutcome::Extracted(extracted) => (
                    extracted
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    String::new(),
                ),
                ExtractOutcome::Skipped { reason, .. } => (String::new(), reason.clone()),
            };
            let ordinal = stream.ordinal.to_string();
            let language = stream.language.clone().unwrap_or_default();
            let title = stream.title.clone().unwrap_or_default();
            let codec = stream.codec.clone();
            println!(
                "{}",
                pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, [leaf, leaf, leaf, leaf, leaf, leaf]],
                    data = ["4", [ordinal, language, title, codec, path, detail]]
                )
                .unwrap()
            );
        }
        println!(
            "{}",
            pn_emit!(
                protocol = proto,
                negkey = &neg,
                schema = [leaf, leaf],
                data = ["1", "DONE"]
            )
            .unwrap()
        );
        return;
    }

    if args.studio {
        let manifest_bytes = match tokio::fs::read(&args.input).await {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("Studio manifest read failed: {}", e);
                std::process::exit(1);
            }
        };
        let manifest: StudioRenderManifest = match serde_json::from_slice(&manifest_bytes) {
            Ok(manifest) => manifest,
            Err(e) => {
                eprintln!("Studio manifest is invalid: {}", e);
                std::process::exit(1);
            }
        };
        if manifest.sources.is_empty() || manifest.total_duration_ms == 0 {
            eprintln!("Studio manifest has no usable video sources");
            std::process::exit(1);
        }
        let manifest_path = PathBuf::from_str(&args.input).unwrap_or_else(|_| PathBuf::from("studio.json"));
        let concat_path = manifest_path.parent().unwrap_or(std::path::Path::new("."))
            .join("studio.ffconcat");
        if let Err(e) = write_ffconcat(&concat_path, &manifest.sources) {
            eprintln!("Studio concat list failed: {}", e);
            std::process::exit(1);
        }
        let params = studio_ffmpeg_params(&manifest, &concat_path, std::path::Path::new(&args.output));
        let totalframe = (manifest.render_duration_ms() as f64
            * manifest.fps_num as f64 / manifest.fps_den.max(1) as f64 / 1000.0)
            .ceil() as u64;
        log.line(&format!(
            "studio manifest: {} source(s), {}ms, {} frames",
            manifest.sources.len(), manifest.total_duration_ms, totalframe
        ));
        run_with_progress(&mut proto, &neg, encoder, params, totalframe, args.cancelfile, args.logfile, &mut log).await;
        return;
    }

    // A bare file name's parent is the empty path, which is the current directory.
    let concfilepath = PathBuf::from_str(&args.input).unwrap()
        .parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
        .canonicalize().unwrap()
        .join("PNmpeg_Concat.txt");

    let intro_dir = args.intro_dir.as_deref().filter(|path| !path.trim().is_empty());
    let outro_dir = args.outro_dir.as_deref().filter(|path| !path.trim().is_empty());
    // One preparation per configured end. Each is transcoded against the episode's own stream
    // properties, so an intro and an outro from folders in different formats both come back
    // stream-copy compatible with the file they are joined to — and with each other.
    let selected_subinput = match intro_dir {
        Some(intro_dir) => Some(prepare_concat_side(&args, intro_dir, ConcatSide::Intro, &mut log)),
        // Without an intro folder the legacy candidate list is what may still supply one. An outro
        // has no such path — it only ever arrives as a folder.
        None => log.step("select_subinput", || select_subinput(&args.input, &args.candidate, &args.subinput)),
    };
    let selected_outro = outro_dir
        .map(|outro_dir| prepare_concat_side(&args, outro_dir, ConcatSide::Outro, &mut log));
    log.line(&format!(
        "selected_subinput={:?} selected_outro={:?}",
        selected_subinput, selected_outro
    ));

    if args.joinconcat || args.joinass {
        let mut join_inputs = Vec::new();
        if intro_dir.is_some() || args.subinput.is_some() {
            if let Some(intro) = &selected_subinput {
                join_inputs.push(intro.clone());
            }
        }
        join_inputs.push(args.input.clone());
        join_inputs.extend(args.candidate.iter().cloned());
        // Last, after every joined part: an outro ends the release, not each piece of it.
        if let Some(outro) = &selected_outro {
            join_inputs.push(outro.clone());
        }
        let mut totalframe: u64 = 0;
        let parent = PathBuf::from_str(&args.input).unwrap()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let joinfile = parent
            .canonicalize()
            .unwrap_or(parent)
            .join("PNmpeg_Keycode_Concat.txt");
        let mut file = File::create(&joinfile).await.unwrap();
        log.line(&format!("join inputs: {:?}", join_inputs));
        for input in &join_inputs {
            let counted = log.step(
                &format!("ffprobe -count_packets {} (full demux)", input),
                || ffprobe_frame(input),
            );
            log.line(&format!("{} -> {:?} frames", input, counted));
            totalframe += counted.unwrap_or(0);
            let canon = PathBuf::from_str(input).unwrap()
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(input))
                .display()
                .to_string();
            file.write(format!("file '{}'\n", canon.replace('\'', "'\\''")).as_bytes()).await.unwrap();
        }
        drop(file);

        let mut params = if args.joinconcat {
            Vec::from(CONCAT)
        } else {
            // The join re-encodes, so it wants the same standard preset an ordinary encode uses —
            // including an operator's file, or a join would ship at different settings.
            let mut p = resolve_preset("standard").unwrap().params;
            p.insert(0, FfmpegParams::Safe(Cow::Borrowed("0")));
            p.insert(0, FfmpegParams::Format(Cow::Borrowed("concat")));
            p
        };
        for i in params.iter_mut() {
            match i {
                FfmpegParams::Input(a) => {
                    let c = a
                        .replace("CONCATFILEV", &joinfile.display().to_string())
                        .replace("INPUTFILEV", &joinfile.display().to_string());
                    *i = FfmpegParams::Input(Cow::Owned(c));
                }
                FfmpegParams::BasicFilter(a) => {
                    let chain = match args.ass {
                        Some(ref b) => a.replace("INPUTFILEASS", &quote_filter_value(b)),
                        None => without_subtitles(a),
                    };
                    *i = FfmpegParams::BasicFilter(Cow::Owned(chain));
                }
                FfmpegParams::Map(a) => {
                    *i = FfmpegParams::Map(Cow::Owned(a.replace("JPN_INDEX", "a:0")));
                }
                FfmpegParams::Output(a) => {
                    *i = FfmpegParams::Output(Cow::Owned(a.replace("OUTFILEV", &args.output)));
                }
                _ => {}
            }
        }
        log.line(&format!("join totalframe={}", totalframe));
        run_with_progress(&mut proto, &neg, encoder, params, totalframe, args.cancelfile, args.logfile, &mut log).await;
        return;
    }

    let subinput_for_legacy = selected_subinput.clone();
    let input_for_legacy = args.input.clone();
    // The legacy path muxes exactly two inputs through a complex filter, so it can only ever be an
    // intro and the episode. A configured outro is a third part and has to go through the list file.
    let use_legacy = args.concat && intro_dir.is_none() && outro_dir.is_none() && !args.candidate.is_empty() && log.step(
        "ffprobe framerate/samplerate compatibility check",
        || subinput_for_legacy.as_ref().map(|p| {
            ffprobe_framerate(p) != ffprobe_framerate(&input_for_legacy) ||
            ffprobe_samplerate(p) != ffprobe_samplerate(&input_for_legacy)
        }).unwrap_or(false),
    );
    log.line(&format!("use_legacy={}", use_legacy));

    let mut concfile = match args.concat && !use_legacy {
        true => Some(File::create(&concfilepath).await.unwrap()),
        false => None,
    };

    // The preset was resolved once at startup; this is the same answer, not a second reading of the
    // flags. The concat tables stay compiled in — they are not a quality choice, they are how an
    // intro is stitched on — and `active_preset` is None for exactly the runs that need them.
    let mut params: Vec<FfmpegParams> = match &active_preset {
        Some(preset) => preset.params.clone(),
        None if args.concat && !use_legacy => Vec::from(CONCAT),
        None => Vec::from(CONCAT_LEGACY),
    };

    log.line(&format!("{} ffmpeg parameter(s) from the selected preset", params.len()));
    if chunked_run(active_preset.as_ref(), &args) {
        wait_for_chunked_input(&args, &mut log);
    }
    let audio_index = if !args.concat || args.legacyconcat {
        let lang = args.lang.clone();
        let input = args.input.clone();
        log.step("ffprobe audio language streams", || {
            lang.as_deref()
                .and_then(|lang| ffprobe_lang(&input, lang).map(|idx| idx.to_string()))
                .unwrap_or_else(|| wrap("a:0"))
        })
    } else {
        wrap("1")
    };
    log.line(&format!("audio_index={}", audio_index));

    let mut audio_encoder = source_audio_encoder(None);
    if active_preset.is_some() && !args.concat && !args.legacyconcat {
        let codec = log.step("ffprobe selected audio codec", || ffprobe_audio_codec(&args.input, &audio_index));
        audio_encoder = source_audio_encoder(codec.as_deref());
        apply_source_audio_encoder(&mut params, audio_encoder);
        log.line(&format!("selected source audio codec={}, encoder={audio_encoder}", codec.as_deref().unwrap_or("unknown")));
    }

    let idle_gated = runs_idle_gated(active_preset.as_ref(), &args);
    if adopts_linear_prefix(active_preset.as_ref()) || idle_gated {
        let preset = active_preset
            .as_ref()
            .expect("an adopted prefix or an idle encode implies a preset");
        // A background encode under Caramel Analysis is one ffmpeg process, so it follows scene CRFs
        // as zones. The pass runs on one segment: it is background work too, if not a gated one.
        let zoned = (idle_gated && preset.caramel_analysis())
            .then(|| preset.with_x264_zones(&caramel_zones(&args, preset, x264_config.crf, 1, &mut log)));
        let preset = zoned.as_ref().unwrap_or(preset);
        // A background preset that also encodes ahead has a prefix waiting for it, and adopting it
        // is the whole point: that speculation was itself gated, so the work is already background
        // work and re-doing it here would only spend the machine twice.
        let mut handoff = finish_linear_aot(&args, preset, &audio_index, &logo, &proto, &neg, &mut log);
        // Nothing to adopt. An ordinary preset falls through to the linear encode below; a
        // background one cannot, because that encode would run at full speed with nothing to stop
        // it. It runs the same gated encoder here instead and adopts its own output.
        if matches!(handoff, Ok(false)) && idle_gated {
            handoff = match start_idle_gated_encode(&args, preset, &logo, &mut log) {
                Ok(idle) => {
                    let result = finish_linear_aot(&args, preset, &audio_index, &logo, &proto, &neg, &mut log);
                    match (idle.error(), result) {
                        // The thread's own account of the failure is the specific one; whatever the
                        // handoff made of the state file disappearing underneath it is not.
                        (Some(reason), _) => Err(reason),
                        (None, Ok(false)) => Err(
                            "idle encode produced nothing to adopt".to_string(),
                        ),
                        (None, other) => other,
                    }
                }
                Err(reason) => Err(reason),
            };
        }
        match handoff {
            Ok(true) => {
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["1", "DONE"]
                ).unwrap());
                return;
            }
            Ok(false) => {}
            Err(error) if error == "cancelled" => {
                log.line("linear AOT handoff cancelled");
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["3", "CANCELFILE"]
                ).unwrap());
                return;
            }
            Err(error) => {
                log.line(&format!("linear AOT handoff failed: {error}"));
                eprintln!("pnmpeg linear AOT handoff failed: {error}");
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["2", "0"]
                ).unwrap());
                return;
            }
        }
    }

    // ffmpeg does not make the directory it writes into; the chunked encode does, so both do.
    if let Some(parent) = Path::new(&args.output).parent().filter(|parent| !parent.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }

    // The corrected episode-scale benchmark showed a latency win only for VerySlow. Every other
    // CPU preset stays on the established linear ffmpeg path below.
    if chunked_run(active_preset.as_ref(), &args) {
        // Without `--ass` nothing is burned in: the chain loses its subtitle step.
        let base_filter = match args.ass {
            Some(_) => chunk_base_filter(active_preset.as_ref()),
            None => without_subtitles(&chunk_base_filter(active_preset.as_ref())),
        };
        let output = PathBuf::from(&args.output);
        let plan = output.parent().map(|parent| parent.join("parallel.plan"));
        let workers = std::env::var("PN_PARALLEL_WORKERS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map(|value| value.get()).unwrap_or(1));
        // The headroom cap exists because a 12-worker fallback was OOM-killed mid-encode. Recording
        // what it decided, and on what reading, is what makes the next one answerable without
        // reconstructing the host's memory after the fact.
        log.line(&format!(
            "parallel chunked encode requested with {} workers, {} after memory headroom — {}",
            workers,
            pnx264::parallel::memory_worker_limit(workers),
            memory_line()
        ));
        let mut encoder = x264_config.clone();
        encoder.plan_only = false;
        if let Some(preset) = active_preset.as_ref().filter(|preset| preset.caramel_analysis()) {
            encoder.caramel = Some(caramel_scene_crf(Path::new(&args.input), preset, x264_config.crf, &mut log));
        }
        let caramel_model = encoder.caramel.as_ref().and_then(|caramel| caramel.model.clone());
        let result = pnx264::parallel::encode_parallel(
            pnx264::parallel::ParallelConfig {
                ffmpeg: resolve_runtime_binary("ffmpeg"),
                ffprobe: resolve_runtime_binary("ffprobe"),
                input: PathBuf::from(&args.input),
                output,
                subtitle: PathBuf::from(args.ass.as_deref().unwrap_or_default()),
                filter: logo.apply(base_filter),
                cancel_file: args.cancelfile.as_deref().map(PathBuf::from),
                plan: plan.filter(|path| path.exists()),
                workers,
                encoder,
                audio_map: audio_index.clone(),
                audio_args: source_audio_args(audio_encoder),
                output_args: video_metadata_args(),
                scene_report: debug_report(&args),
            },
            |update| {
                let fps = update.fps.round() as u64;
                let bitrate = media_bitrate_kbps(update.bytes, update.media_micros);
                let frame = update.frames;
                let total = update.total_frames;
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, [leaf, leaf, leaf, leaf]],
                    data = ["0", [fps, frame, total, bitrate]]
                ).unwrap());
            },
        );
        match result {
            Ok(summary) => {
                log.line(&format!(
                    "parallel chunked encode done: {} frames (total from {}), {} chunks, {} workers, {} AOT chunks reused, natural={}, {:.2}s",
                    summary.frames,
                    summary.frame_total.label(),
                    summary.chunks,
                    summary.workers,
                    summary.reused_chunks,
                    summary.natural_boundaries,
                    summary.elapsed.as_secs_f64(),
                ));
                if let Some(scenes) = &summary.scenes {
                    log.line(&format!(
                        "caramel analysis: {} scenes over {} frames, crf {}..{} (mean {:.2}, anchor {}), {} chunks without scene records",
                        scenes.scenes,
                        scenes.frames,
                        scenes.min_crf,
                        scenes.max_crf,
                        scenes.mean_crf,
                        x264_config.crf,
                        scenes.unknown_chunks,
                    ));
                    if args.debug {
                        eprintln!(
                            "Caramel: {} scenes, CRF {}..{}, mean {:.2} at anchor {}",
                            scenes.scenes, scenes.min_crf, scenes.max_crf, scenes.mean_crf, x264_config.crf,
                        );
                    }
                    let model = caramel_model.clone().unwrap_or_else(caramel_kernel::model_version);
                    let fps = probe_source(Path::new(&args.input)).map(|probe| probe.context.fps).unwrap_or(0.0);
                    keep_caramel_decisions(&args, model, x264_config.crf, fps, summary.decisions.clone(), &mut log);
                }
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["1", "DONE"]
                ).unwrap());
                return;
            }
            Err(e) if e == "parallel input has fewer than four chunks per worker" => {
                log.line(&format!("parallel chunked encode skipped: {e}; using linear ffmpeg"));
            }
            Err(e) if e == "cancelled" || args.cancelfile.as_deref().is_some_and(|path| Path::new(path).exists()) => {
                log.line("parallel chunked encode cancelled");
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["3", "CANCELFILE"]
                ).unwrap());
                return;
            }
            Err(e) => {
                log.line(&format!("parallel chunked encode failed: {e} — {}", memory_line()));
                eprintln!("pnmpeg parallel encode failed: {e}");
                println!("{}", pn_emit!(
                    protocol = proto,
                    negkey = &neg,
                    schema = [leaf, leaf],
                    data = ["2", "0"]
                ).unwrap());
                return;
            }
        }
    }

    // The linear ffmpeg encode under Caramel Analysis: a preset that does not chunk, or a chunked
    // one whose input was too short to split. ffmpeg follows the scene CRFs as x264 zones.
    if let Some(preset) = active_preset.as_ref().filter(|preset| preset.caramel_analysis()) {
        if !args.concat && !args.legacyconcat {
            let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
            apply_x264_zones(&mut params, &caramel_zones(&args, preset, x264_config.crf, workers, &mut log));
        }
    }

    let mut totalframe: u64 = 0;
    for i in params.iter_mut() {
        match i {
            FfmpegParams::Map(a) => {
                *i = FfmpegParams::Map(Cow::Owned(a.replace("JPN_INDEX", &format!("{}", audio_index))));
            },
            FfmpegParams::Input(a) => {
                let mut c = a.to_string();
                // What gets counted is not always what ffmpeg is handed here. The concat branch
                // passes a list file, and `-f concat` is what makes that readable — ffprobe on its
                // own sees an unrecognised text file and fails, so counting the argument scored the
                // whole intro pass as zero frames and its progress line rendered `frame / 0` with
                // no percentage and no ETA. Count the files that go into the list instead: their
                // sum is what the concatenated output holds.
                let mut counted_inputs: Vec<String> = Vec::new();
                if let Some(ref mut file) = concfile {
                    // Intro, episode, outro, in the order they play. Each end is optional and this
                    // is the one place their order is decided, so a run with only an outro writes
                    // the episode first rather than writing nothing at all.
                    let mut parts = Vec::new();
                    parts.extend(selected_subinput.clone());
                    parts.push(args.input.clone());
                    parts.extend(selected_outro.clone());
                    for part in &parts {
                        let canon = PathBuf::from_str(part).unwrap().canonicalize().unwrap().display().to_string();
                        file.write(format!("file '{}'\n", canon).as_bytes()).await.unwrap();
                        counted_inputs.push(canon);
                    }
                    c = c.replace("CONCATFILEV", &concfilepath.display().to_string());
                } else {
                    c = c.replace("INPUTFILEV", &args.input);
                    if let Some(ref b) = selected_subinput {
                        c = c.replace("CONCATFILEV", b);
                    }
                    counted_inputs.push(c.clone());
                }
                // The long pole before ffmpeg starts: -count_packets demuxes the whole file, and
                // until this log existed a slow or hung count looked exactly like a dead encoder.
                for input in &counted_inputs {
                    let counted = log.step(
                        &format!("ffprobe -count_packets {} (full demux)", input),
                        || ffprobe_frame(input),
                    );
                    log.line(&format!("{} -> {:?} frames", input, counted));
                    totalframe += counted.unwrap_or(0);
                }
                *i = FfmpegParams::Input(Cow::Owned(c));
            },
            FfmpegParams::BasicFilter(a) => {
                let chain = match args.ass {
                    Some(ref b) => a.replace("INPUTFILEASS", &quote_filter_value(b)),
                    None => without_subtitles(a),
                };
                // Appended last, so the logo lands on the frame the encoder is about to write —
                // after any scaling the preset does, not before it.
                *i = FfmpegParams::BasicFilter(Cow::Owned(logo.apply(chain)));
            }
            FfmpegParams::Output(a) => {
                *i = FfmpegParams::Output(Cow::Owned(a.replace("OUTFILEV", &args.output)));
            }
            FfmpegParams::R(a) => {
                if a.contains("FPSV") {
                    let fps = log.step("ffprobe framerate", || ffprobe_framerate(&args.input))
                        .map(|(n, d)| format!("{}/{}", n, d))
                        .unwrap_or_else(|| "24".to_string());
                    *i = FfmpegParams::R(Cow::Owned(a.replace("FPSV", &fps)));
                }
            },
            _ => ()
        }
    }

    // A server that publishes HLS and nothing else has no use for the MP4 this run would otherwise
    // write — the broker would only take it apart into the same chunks. The intro concat arrives
    // here too, and is as much a final mux as the encode: it stream-copies what it joins.
    if let Some(directory) = args.hls.as_deref() {
        if let Err(error) = retarget_params_to_hls(&mut params, Path::new(directory), &args.input, scale_height(active_preset.as_ref()), args.hls_name_template(), &mut log) {
            log.line(&format!("HLS output could not be prepared: {error}"));
            eprintln!("pnmpeg HLS output could not be prepared: {error}");
            println!("{}", pn_emit!(
                protocol = proto,
                negkey = &neg,
                schema = [leaf, leaf],
                data = ["2", "0"]
            ).unwrap());
            return;
        }
    }

    log.line(&format!("totalframe={} — handing off to ffmpeg", totalframe));
    run_with_progress(&mut proto, &neg, encoder, params, totalframe, args.cancelfile, args.logfile, &mut log).await;
}

async fn run_with_progress(
    proto: &mut Protocol,
    neg: &str,
    mut encoder: FFmpeg,
    params: Vec<FfmpegParams>,
    totalframe: u64,
    cancelfile: Option<String>,
    logfile: Option<String>,
    log: &mut ToolLog,
) {
    log.line(&format!("spawning ffmpeg ({} expected frames)", totalframe));
    // A total of zero is not fatal — the encode runs and reports frames either way — but every
    // percentage and ETA downstream divides by it, so the whole run renders as `frame / 0` with no
    // progress bar. That is worth naming here, because it means a `-count_packets` above failed and
    // said so only by returning None.
    if totalframe == 0 {
        log.line("WARNING: counted 0 total frames — progress will carry no percentage or ETA");
    }
    let (tx, mut rx): (UnboundedSender<RpbData>, UnboundedReceiver<RpbData>) = mpsc::unbounded_channel();
    let _thr = tokio::spawn(async move {
        do_comm_encode_ffmpeg(
            &mut encoder,
            params,
            tx,
            Some(totalframe),
            cancelfile,
            logfile,
        ).await;
    });

    let mut last: Option<Instant> = None;
    let mut first_progress = true;
    while let Some(val) = rx.recv().await {
        match val {
            RpbData::Progress(fps, frame, total, bitrate) => {
                if first_progress {
                    // The single most useful line in the file: everything before it is setup, and
                    // a run that never reaches it never started encoding at all.
                    log.line(&format!("first ffmpeg progress frame={} fps={}", frame, fps));
                    first_progress = false;
                }
                if last.map(|t| t.elapsed() < Duration::from_secs(5)).unwrap_or(false) {
                    continue;
                }
                last = Some(Instant::now());
                println!("{}",
                    pn_emit!(
                        protocol = proto,
                        negkey = neg,
                        schema = [leaf, [leaf, leaf, leaf, leaf]],
                        data   = ["0", [fps, frame, total, bitrate]]
                    ).unwrap()
                )
            }
            RpbData::Warning(warning) => {
                log.line(&format!("warning: {}", warning));
                println!("{}",
                    pn_emit!(
                        protocol = proto,
                        negkey = neg,
                        schema = [leaf, leaf],
                        data   = ["4", warning]
                    ).unwrap()
                )
            }
            RpbData::Done(a) => {
                log.line(&format!("ffmpeg done: {}", a));
                println!("{}",
                    pn_emit!(
                        protocol = proto,
                        negkey = neg,
                        schema = [leaf, leaf],
                        data   = ["1", a]
                    ).unwrap()
                )
            }
            RpbData::Fail => {
                log.line("ffmpeg failed");
                println!("{}",
                    pn_emit!(
                        protocol = proto,
                        negkey = neg,
                        schema = [leaf, leaf],
                        data   = ["2", "0"]
                    ).unwrap()
                )
            }
            RpbData::CancelFile => {
                log.line("ffmpeg cancelled");
                println!("{}",
                    pn_emit!(
                        protocol = proto,
                        negkey = neg,
                        schema = [leaf, leaf],
                        data   = ["3", "CANCELFILE"]
                    ).unwrap()
                )
            }
        }
    }
}

// Resolves one end's folder to the single file the concat will actually use, transcoding a variant
// when nothing retained is already stream-copy compatible. A folder that was configured and cannot
// be used is fatal: continuing would ship a release silently missing that end.
fn prepare_concat_side(
    args: &Args,
    folder: &str,
    side: ConcatSide,
    log: &mut ToolLog,
) -> String {
    let prepared = log.step(
        &format!("prepare_compatible_concat from {} (may transcode the {})", folder, side.label()),
        || {
            let preset_name = args.intro_preset.as_deref().ok_or_else(|| {
                "--intro-preset is required when --intro-dir or --outro-dir is used for concat"
                    .to_string()
            })?;
            let preset = resolve_preset(preset_name)
                .ok_or_else(|| format!("unknown intro preset `{preset_name}`"))?;
            prepare_compatible_concat(Path::new(&args.input), Path::new(folder), &preset, side)
        },
    );
    match prepared {
        Ok(path) => path.display().to_string(),
        Err(e) => {
            log.line(&format!("{} preparation failed: {}", side.label(), e));
            eprintln!("{} preparation failed: {}", side.title(), e);
            std::process::exit(1);
        }
    }
}

// Which end of the episode a retained variant is being prepared for. It changes nothing about how
// the variant is encoded — both ends are stream-copied against the same episode — but it does decide
// which side of the AV1 boundary check the variant sits on, and what the operator is told when the
// folder is unusable.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ConcatSide {
    Intro,
    Outro,
}

impl ConcatSide {
    fn label(self) -> &'static str {
        match self {
            ConcatSide::Intro => "intro",
            ConcatSide::Outro => "outro",
        }
    }

    fn title(self) -> &'static str {
        match self {
            ConcatSide::Intro => "Intro",
            ConcatSide::Outro => "Outro",
        }
    }
}

fn prepare_compatible_concat(
    main: &Path,
    concat_dir: &Path,
    preset: &ResolvedPreset,
    side: ConcatSide,
) -> Result<PathBuf, String> {
    let label = side.label();
    let target = ffprobe_concat_media(main)
        .ok_or_else(|| format!("could not probe concat streams in `{}`", main.display()))?;
    if preset.output_video_codec().as_deref() != Some(target.video_codec.as_str()) {
        return Err(format!(
            "{label} preset `{}` encodes {}, but the episode contains {}",
            preset.name,
            preset
                .output_video_codec()
                .unwrap_or_else(|| "no video codec".to_string()),
            target.video_codec,
        ));
    }
    let mut files = std::fs::read_dir(concat_dir)
        .map_err(|e| format!("could not read `{}`: {}", concat_dir.display(), e))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let temporary = path.file_name().and_then(|name| name.to_str())
                .map(|name| name.contains(".tmp."))
                .unwrap_or(false);
            path.is_file() && !temporary && path.extension().and_then(|ext| ext.to_str()).map(|ext| {
                matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "mov" | "webm" | "m4v")
            }).unwrap_or(false)
        })
        .collect::<Vec<_>>();
    files.sort();
    if files.is_empty() {
        return Err(format!("{label} folder `{}` contains no videos", concat_dir.display()));
    }

    let mut source: Option<(PathBuf, ConcatMedia)> = None;
    for path in &files {
        let Some(media) = ffprobe_concat_media(path) else {
            continue;
        };
        if media == target
            && (target.video_codec != "av1" || av1_boundary_is_playable(path, main, side))
        {
            return Ok(path.clone());
        }
        let generated = path.file_name().and_then(|name| name.to_str())
            .map(|name| name.starts_with("pnmpeg_compat_"))
            .unwrap_or(false);
        let replace = match &source {
            None => true,
            Some((current_path, current)) => {
                let current_generated = current_path.file_name().and_then(|name| name.to_str())
                    .map(|name| name.starts_with("pnmpeg_compat_"))
                    .unwrap_or(false);
                (current_generated && !generated)
                    || (current_generated == generated
                        && (media.fps_num as u64 * current.fps_den as u64
                            > current.fps_num as u64 * media.fps_den as u64))
            }
        };
        if replace {
            source = Some((path.clone(), media));
        }
    }
    let (source, _) = source.ok_or_else(|| {
        format!("{label} folder `{}` contains no probeable video with audio", concat_dir.display())
    })?;
    let signature = serde_json::to_vec(&target).map_err(|e| e.to_string())?;
    let signature_hash = format!("{:x}", md5::compute(signature));
    let cache = concat_dir.join(format!("pnmpeg_compat_{}.mp4", signature_hash));
    let temporary = concat_dir.join(format!("pnmpeg_compat_{}.tmp.mp4", signature_hash));
    std::fs::remove_file(&temporary).ok();
    encode_compatible_concat(&source, &temporary, &target, preset, side)?;
    let encoded = ffprobe_concat_media(&temporary)
        .ok_or_else(|| format!("could not probe generated {label} variant"))?;
    if encoded != target {
        std::fs::remove_file(&temporary).ok();
        return Err(format!("generated {label} is still incompatible: {:?} != {:?}", encoded, target));
    }
    if target.video_codec == "av1" && !av1_boundary_is_playable(&temporary, main, side) {
        std::fs::remove_file(&temporary).ok();
        return Err(format!(
            "generated AV1 {label} matches the stream properties but fails across the concat boundary"
        ));
    }
    if cache.exists() {
        std::fs::remove_file(&cache).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&temporary, &cache).map_err(|e| e.to_string())?;
    Ok(cache)
}

// AV1 sequence headers can differ while ffprobe reports identical stream properties. Build the
// exact stream-copy transition the final concat will use, then decode across that boundary; a
// retained file is trusted only when both halves are playable as one stream.
// The variant sits before the episode for an intro and after it for an outro, and it is the
// transition itself that is being tested — so the pair is built in the order it will actually play,
// and the seek lands on whichever boundary that produces.
fn av1_boundary_is_playable(variant: &Path, main: &Path, side: ConcatSide) -> bool {
    let (first, second) = match side {
        ConcatSide::Intro => (variant, main),
        ConcatSide::Outro => (main, variant),
    };
    av1_concat_copy_is_playable(first, second)
}

fn av1_concat_copy_is_playable(intro: &Path, main: &Path) -> bool {
    let Some(intro_ms) = ffprobe_duration_millis(intro) else {
        return false;
    };
    let parent = main.parent().unwrap_or_else(|| Path::new("."));
    let stem = format!(".pnmpeg-av1-concat-check-{}", std::process::id());
    let list = parent.join(format!("{stem}.txt"));
    let output = parent.join(format!("{stem}.mp4"));
    let quote = |path: &Path| {
        path.canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
    };
    if std::fs::write(
        &list,
        format!("file '{}'
file '{}'
", quote(intro), quote(main)),
    )
    .is_err()
    {
        return false;
    }
    let through_boundary = format!("{:.3}", intro_ms as f64 / 1000.0 + 1.5);
    let copied = Command::new(resolve_runtime_binary("ffmpeg"))
        .args(["-v", "error", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-t", &through_boundary, "-c", "copy", "-y"])
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let seek = format!("{:.3}", intro_ms.saturating_sub(250) as f64 / 1000.0);
    let decoded = copied
        && Command::new(resolve_runtime_binary("ffmpeg"))
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-ss", &seek, "-t", "1.75", "-map", "0:v:0", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    std::fs::remove_file(list).ok();
    std::fs::remove_file(output).ok();
    decoded
}

fn encode_compatible_concat(
    source: &Path,
    output: &Path,
    target: &ConcatMedia,
    preset: &ResolvedPreset,
    side: ConcatSide,
) -> Result<(), String> {
    use pandora_toolchain::lib::mpeg::core::run_ffmpeg_params;

    let sar = target.sample_aspect_ratio.replace(':', "/");
    let filter = format!(
        "scale={}:{}:flags=lanczos,setsar={},format={}",
        target.width, target.height, sar, target.pixel_format
    );
    let fps = format!("{}/{}", target.fps_num, target.fps_den);
    let mut params = preset.params.clone();
    let mut map_index = 0usize;
    let mut has_rate = false;
    let mut has_channels = false;
    for param in &mut params {
        match param {
            FfmpegParams::Input(_) => {
                *param = FfmpegParams::Input(Cow::Owned(source.display().to_string()));
            }
            FfmpegParams::BasicFilter(_) => {
                *param = FfmpegParams::BasicFilter(Cow::Owned(filter.clone()));
            }
            FfmpegParams::Map(_) => {
                *param = FfmpegParams::Map(Cow::Borrowed(if map_index == 0 {
                    "0:v:0"
                } else {
                    "0:a:0"
                }));
                map_index += 1;
            }
            FfmpegParams::R(_) => {
                *param = FfmpegParams::R(Cow::Owned(fps.clone()));
            }
            FfmpegParams::Ca(_) if target.audio_codec == "mp3" => {
                *param = FfmpegParams::Ca(Cow::Borrowed("libmp3lame"));
            }
            FfmpegParams::Ca(_) if target.audio_codec == "aac" => {
                *param = FfmpegParams::Ca(Cow::Borrowed("aac"));
            }
            FfmpegParams::Ar(_) => {
                *param = FfmpegParams::Ar(Cow::Owned(target.sample_rate.to_string()));
                has_rate = true;
            }
            FfmpegParams::Ac(_) => {
                *param = FfmpegParams::Ac(Cow::Owned(target.channels.to_string()));
                has_channels = true;
            }
            FfmpegParams::Output(_) => {
                *param = FfmpegParams::Output(Cow::Owned(output.display().to_string()));
            }
            _ => {}
        }
    }
    params.retain(|param| {
        !matches!(param, FfmpegParams::NoStats | FfmpegParams::Progress(_))
    });
    let output_index = params
        .iter()
        .position(|param| matches!(param, FfmpegParams::Output(_)))
        .ok_or_else(|| format!("preset `{}` has no output parameter", preset.name))?;
    let mut compatibility = Vec::new();
    if !params.iter().any(|param| matches!(param, FfmpegParams::R(_))) {
        compatibility.push(FfmpegParams::R(Cow::Owned(fps)));
    }
    if !has_rate {
        compatibility.push(FfmpegParams::Ar(Cow::Owned(target.sample_rate.to_string())));
    }
    if !has_channels {
        compatibility.push(FfmpegParams::Ac(Cow::Owned(target.channels.to_string())));
    }
    params.splice(output_index..output_index, compatibility);
    let ok = run_ffmpeg_params(params);
    if ok {
        Ok(())
    } else {
        std::fs::remove_file(output).ok();
        Err(format!("ffmpeg could not convert {} `{}`", side.label(), source.display()))
    }
}

fn select_subinput(input: &String, candidates: &Vec<String>, subinput: &Option<String>) -> Option<String> {
    if !candidates.is_empty() {
        let main_fps = ffprobe_framerate(input);
        let main_sr = ffprobe_samplerate(input);
        let mut best_match: Option<(usize, &String)> = None;
        let mut highest_fps: Option<(&String, (u32, u32))> = None;
        for candidate in candidates {
            let cand_fps = ffprobe_framerate(candidate);
            let cand_sr = ffprobe_samplerate(candidate);
            if let Some(fps) = cand_fps {
                match highest_fps {
                    None => highest_fps = Some((candidate, fps)),
                    Some((_, hfps)) => {
                        if fps.0 * hfps.1 > hfps.0 * fps.1 {
                            highest_fps = Some((candidate, fps));
                        }
                    }
                }
            }

            let mut score = 0usize;
            if main_fps.is_some() && cand_fps == main_fps { score += 1; }
            if main_sr.is_some() && cand_sr == main_sr { score += 1; }
            if score > best_match.map(|(s, _)| s).unwrap_or(0) {
                best_match = Some((score, candidate));
            }
        }

        if let Some((score, path)) = best_match {
            if score >= 2 {
                Some(path.clone())
            } else {
                highest_fps.map(|(p, _)| p.clone())
            }
        } else {
            None
        }
    } else {
        subinput.clone()
    }
}

fn quote_filter_value(value: &str) -> String {
    format!("'{}'", escape_filter_value(value))
}

#[cfg(test)]
mod tests {
    use super::{
        Args, active_preset, adopts_linear_prefix, encodes_in_chunks, media_bitrate_kbps,
        planner_encoder_config, quote_filter_value, scale_height, source_audio_args, source_audio_encoder,
        apply_source_audio_encoder, FfmpegParams, without_subtitles,
    };
    use clap::Parser;
    use std::borrow::Cow;

    // An encode without `--ass` runs the preset's chain minus its subtitle step, wherever it sits.
    #[test]
    fn an_encode_without_subtitles_drops_only_the_subtitle_step() {
        assert_eq!(without_subtitles("ass=INPUTFILEASS,format=yuv420p"), "format=yuv420p");
        assert_eq!(
            without_subtitles("scale=-2:'min(720,ih)':flags=lanczos,ass=INPUTFILEASS,format=yuv420p"),
            "scale=-2:'min(720,ih)':flags=lanczos,format=yuv420p"
        );
        assert_eq!(without_subtitles("hqdn3d,ass=INPUTFILEASS:fontsdir=/f"), "hqdn3d");
        assert_eq!(without_subtitles("ass=INPUTFILEASS"), "null");
    }

    #[test]
    fn only_aac_source_audio_is_copied() {
        assert_eq!(source_audio_args(source_audio_encoder(Some("aac"))), ["-c:a", "copy"]);
        for codec in [Some("mp3"), Some("flac"), Some("dts"), Some("opus"), None] {
            assert_eq!(source_audio_args(source_audio_encoder(codec)), ["-c:a", "aac", "-b:a", "192k"]);
        }
    }

    #[test]
    fn episode_audio_policy_overrides_preset_codec() {
        use FfmpegParams::{Ac, Ar, Ba, Ca, Output, Passthrough};

        let preset = vec![
            Ca(Cow::Borrowed("libopus")),
            Ba(Cow::Borrowed("128k")),
            Ar(Cow::Borrowed("48000")),
            Ac(Cow::Borrowed("2")),
            Passthrough(vec!["-codec:a:0".into(), "libmp3lame".into()]),
            Output(Cow::Borrowed("output.mp4")),
        ];
        let mut params = preset.clone();
        apply_source_audio_encoder(&mut params, source_audio_encoder(Some("mp3")));
        assert!(matches!(params.as_slice(), [Ba(_), Ar(_), Ac(_), Passthrough(_), Ca(codec), Output(_)] if codec == "aac"));

        let mut params = preset;
        apply_source_audio_encoder(&mut params, source_audio_encoder(Some("aac")));
        assert!(matches!(params.as_slice(), [Passthrough(_), Ca(codec), Output(_)] if codec == "copy"));
    }

    fn parsed(extra: &[&str]) -> Args {
        let mut argv = vec!["pnmpeg", "--input", "in.mkv", "--output", "out.mp4"];
        argv.extend_from_slice(extra);
        Args::parse_from(argv)
    }

    // The encode worker spells its choice as `--preset <name>`; a hand-written run and the download
    // worker's speculative pass still spell it as a flag. Both have to reach the same preset, or
    // the two halves of one episode are encoded differently.
    #[test]
    fn a_flag_and_the_name_it_stands_for_select_the_same_preset() {
        for (flag, name) in [
            ("--x264", "standard"),
            ("--veryslow", "veryslow"),
            ("--pseudolossless", "pseudolossless"),
            ("--dummy", "dummy"),
            ("--gpu", "gpu"),
            ("--720p", "720p"),
            ("--480p", "480p"),
        ] {
            let by_flag = active_preset(&parsed(&[flag])).expect(flag);
            let by_name = active_preset(&parsed(&["--preset", name])).expect(name);
            assert_eq!(by_flag.name, by_name.name, "{flag} and --preset {name} disagree");
            assert_eq!(
                planner_encoder_config(Some(&by_flag)).crf,
                planner_encoder_config(Some(&by_name)).crf,
                "{flag} and --preset {name} would encode ahead at different CRFs",
            );
        }
    }

    // The regression this guards: the worker moved from `--x264` to `--preset standard`, and every
    // ahead-of-time decision was still reading the boolean flags. The encode kept working, so
    // nothing failed — it just silently stopped adopting the prefix the download worker had
    // already spent CPU producing.
    #[test]
    fn the_presets_that_encode_ahead_do_so_under_either_spelling() {
        for argv in [
            vec!["--x264"],
            vec!["--preset", "standard"],
            vec!["--pseudolossless"],
            vec!["--preset", "av1"],
            vec![],
        ] {
            let preset = active_preset(&parsed(&argv));
            assert!(adopts_linear_prefix(preset.as_ref()), "{argv:?} lost its AOT handoff");
            assert!(!encodes_in_chunks(preset.as_ref()), "{argv:?} should stay linear");
        }
        for argv in [vec!["--veryslow"], vec!["--preset", "veryslow"]] {
            let preset = active_preset(&parsed(&argv));
            assert!(encodes_in_chunks(preset.as_ref()), "{argv:?} lost parallel chunking");
            assert!(!adopts_linear_prefix(preset.as_ref()), "{argv:?} chunks instead of adopting");
        }
        // Not libx264, and a filter that must run exactly once in the encode that writes the file.
        for argv in [vec!["--gpu"], vec!["--preset", "720p"], vec!["--480p"]] {
            let preset = active_preset(&parsed(&argv));
            assert!(!adopts_linear_prefix(preset.as_ref()), "{argv:?} must not encode ahead");
            assert!(!encodes_in_chunks(preset.as_ref()), "{argv:?} must not chunk");
        }
        // A concat is not an encode and has nothing to adopt.
        for argv in [vec!["--concat"], vec!["--legacyconcat"]] {
            let preset = active_preset(&parsed(&argv));
            assert!(!adopts_linear_prefix(preset.as_ref()), "{argv:?} is not an encode");
            assert!(!encodes_in_chunks(preset.as_ref()), "{argv:?} is not an encode");
        }
    }

    // A concat stitches an intro and/or outro onto an already-encoded file. It is not an encode, so it has no
    // preset and must never try to adopt a speculative prefix.
    #[test]
    fn a_concat_selects_no_preset_but_a_bare_run_defaults_to_standard() {
        assert!(active_preset(&parsed(&["--concat"])).is_none());
        assert!(active_preset(&parsed(&["--legacyconcat"])).is_none());

        // No flags at all is an encode, and it is the standard preset — the same one the parameter
        // selection falls back to, so the AOT settings cannot disagree with the ffmpeg run.
        let bare = active_preset(&parsed(&[])).expect("a bare run still encodes");
        assert_eq!(bare.name, "standard");
        assert_eq!(planner_encoder_config(Some(&bare)).crf, 17.0);
        assert_eq!(
            planner_encoder_config(Some(&bare)).x264_params.as_deref(),
            Some("aq-strength=0.8:aq-mode=3"),
            "the AOT encoder would have dropped the preset's x264 tuning",
        );
    }

    // The release is named after the height that was actually encoded, which only the preset's own
    // filter knows.
    #[test]
    fn the_output_height_follows_the_preset_that_scaled_it() {
        assert_eq!(scale_height(active_preset(&parsed(&["--preset", "720p"])).as_ref()), Some(720));
        assert_eq!(scale_height(active_preset(&parsed(&["--480p"])).as_ref()), Some(480));
        assert_eq!(scale_height(active_preset(&parsed(&["--x264"])).as_ref()), None);
    }

    #[test]
    fn quote_filter_value_escapes_filter_specials() {
        assert_eq!(
            quote_filter_value("C:\\work,subs\\a'b.ass"),
            "'C\\:\\\\work\\,subs\\\\a\\'b.ass'"
        );
    }

    #[test]
    fn bitrate_uses_media_time_instead_of_encoding_speed() {
        assert_eq!(media_bitrate_kbps(1_532_493_872, 878_493_493), 13_955);
        assert_eq!(media_bitrate_kbps(1_000, 0), 0);
    }
}
