# TOOLS.md

CLI tool flags and ASS parsing details.

## `pntrace`

The image tracer has a Pandora-side development server that uses libkagami but does not start or connect to PNdc:

```text
cargo run --bin pntrace
```

The same lab is available from Pandora at `/trace`; it shares the browser's `pandora_token` and calls the bearer-protected `/api/v1/trace` and `/api/v1/trace/ass` endpoints. The desktop includes it as a Trace app. Standalone `pntrace` remains intentionally loopback-oriented and unauthenticated for development.

It binds `127.0.0.1:8788` by default (`--host` / `--port` override it), serves the drag-and-drop trace lab at `/`, accepts raw encoded image bodies at `POST /api/trace`, and converts a trace model at `POST /api/ass`. The ASS route accepts `{ trace, filename?, duration_centiseconds?, seam_overlap? }` (five seconds and a 0.5px overlap by default) and always returns `application/zip` with exactly one sanitized `.ass` entry; there is no raw-ASS page endpoint. Query fields accept `preset` (`logo_ui`, `illustration`, `photo`, or `gradient`) plus `TraceOptions` overrides: `color_count` (1–512), `preserve_gradients`, `color_smoothing`, `path_simplify`, `curve_fit`, `corner_threshold`, `min_area`, `alpha_threshold`, `max_dimension`, and SVG-only `svg_seam_overlap`. The trace response contains `{ trace, svg, elapsed_ms }`; the page previews both source and SVG, toggles palette layers, downloads SVG or versioned trace JSON, and offers `Get as ASS (.zip)` through the real libkagami adapter. The Gradient preset uses higher palette density, exact low-complexity histogram colors, source-space palette reconstruction, boundary-preserving curve fitting, and a restrained 0.25px SVG underlap for subtle ramps. SVG overlap is independently adjustable so cracks can be closed without unnecessarily swelling small artwork. The page's ASS seam-overlap control sends `0`–`4` pixels to the ZIP endpoint; `0.5` is the default. See `kagami-trace/README.md` for the portable model and limits.

Libkagami's `libkagami::tracing::{parse_trace_json, trace_to_ass, trace_json_to_ass}` adapter turns this model into one ASS drawing event per color layer. It maps RGBA to ASS BGR + inverted alpha, emits fitted cubic curves as ASS `b` commands, retains contour winding for holes, and uses `TraceAssOptions` for timing/layer/style fields. Libkagami compacts consecutive line and cubic coordinates under ASS's persistent `l` / `b` modes instead of repeating a mode before every segment. `seam_overlap` defaults to `0.5`, drawing a same-color ASS outline under each fill so independently antialiased regions cannot expose background gaps at shared edges; set it to `0.0` to disable the underlap:

```rust,no_run
use pandora_toolchain::{
    kagami_trace::{TraceOptions, TracePreset, trace_image},
    libkagami::{
        complex::types::AssTime,
        tracing::{TraceAssOptions, trace_to_ass},
    },
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let image = std::fs::read("logo.png")?;
    let trace = trace_image(
        &image,
        &TraceOptions::for_preset(TracePreset::LogoUi),
    )?;
    let ass = trace_to_ass(&trace, &TraceAssOptions {
        end: AssTime::from_centiseconds(1_000),
        ..TraceAssOptions::default()
    })
    .map_err(std::io::Error::other)?;
    std::fs::write("logo.ass", ass.stringify())?;
    Ok(())
}
```

For JSON downloaded from the trace lab, call `trace_json_to_ass(&json, &options)` instead. Defaults produce source-sized PlayRes, one event per color, and a five-second `0:00:00.00`–`0:00:05.00` duration.

## `pnp2p` selection flags

- `--select <index>` downloads exactly one file of the torrent; unchanged, and still what a file picked out of a pack, a probe-backed `/smartcode do`, and `/backup` use.
- `--selects <a,b,c>` downloads a whole selection in **one** process — the info-hash lock allows only one downloader per torrent, so a batch cannot be several `pnp2p` calls. Whitespace is tolerated, duplicates and unparsable entries are dropped, and `--select` may be combined with it. In this mode `pnp2p` emits opcode `6` (`["6", [index, name]]`) the moment a file's last piece is written and flushed, before the rest of the selection finishes; opcodes `0`/`1`/`2`/`3`/`5` keep their usual meanings. `--probe` and the whole-torrent mode are unaffected.
- In any download mode, `pnp2p` emits opcode `7` (`["7", "PROXY_TOO_SLOW"]`) when sustained low speed switches a proxied download to the direct route. The worker uses this event to start its [torrent proxy cooldown](WORKER.md#torrent-routing).
- Public torrents and magnets also announce a built-in extra tracker list. `PNP2P_EXTRA_TRACKERS=off` (also `0`/`false`/`no`) disables it; `default`/`on` keeps the built-in set; any other value is a comma- or whitespace-separated replacement list. `PNP2P_EXTRA_TRACKERS_FILE` loads that list from a file and wins over the variable. Private torrents keep only their own trackers. Magnet metadata lookup may still contact the extras before `private` is known.

## `pncurl` flags

- default: simple GET to `--opcode` path. Client built with `.timeout(Duration::from_secs(600))` — `Req::download` in `lib::http::curl/core.rs`.
- `--drive --env env.pandora`: legacy standalone compatibility mode that reads reusable credentials from the supplied file. It uploads `--link` to Drive + Lulu + Voe in parallel, emitting initialization as protocol opcode `4`, progress as opcode `0`, and results as opcode `1`/`2` per host. Doodstream and Abyss were removed from this mode with the providers themselves; the surviving host ids (`1` Drive, `4` Lulu, `5` Voe) keep their existing values rather than being renumbered, so `2` and `6` are simply gone and the emitted progress tuple now carries three host pairs instead of five. Upload sends have no request deadline, use 256 KiB read buffers and known content lengths, throttle source events to 500ms and protocol progress to roughly 5s, and cache resolved Drive paths under `DB/cache/drive-folders`. `pndc` does not invoke this mode; worker uploads use integrated Lumiere instead. Do not configure this mode after removing VDS provider credentials.
- `--drive --backup`: legacy Drive-only compatibility mode with the same upload behavior and credential restriction.
- `--gscrape`: Google Drive scraper. Parses the file id from the link, GETs the confirm page, extracts the `uuid` from the form, then GETs the final URL with `confirm=t&uuid=...` and streams chunks to `--opcode`. Client timeout 600s.

## `pnmpeg --extractsubs`

`pnmpeg --extractsubs --input <video> --output <dir>` writes every text subtitle track of a container to `<dir>` and reports one opcode `4` row per track as `[ordinal, language, title, codec, filename, detail]`. `ordinal` is the position among subtitle streams — what `-map 0:s:N` selects — not the global stream index, which counts video and audio too. A row with an empty `filename` was skipped and `detail` says why; a row with a filename was extracted and `detail` is empty. Opcode `1` ends the run even when nothing was extractable, so a container of image-only tracks explains itself instead of failing.

Codec mapping lives in `lib::mpeg::subs`: `ass`/`ssa` → `.ass`, `subrip`/`text` → `.srt`, `webvtt` → `.vtt`, `microdvd` → `.sub`, and `mov_text` → `.srt`. Everything is stream-copied except `mov_text`, which is MP4's own text format and has to be transcoded on the way out. Image-based codecs (`hdmv_pgs_subtitle`, `dvd_subtitle`, …) map to nothing and are skipped. ffmpeg exits 0 on an empty track, so a zero-byte result is deleted and reported as skipped rather than handed on as a usable subtitle.

Filenames are `<ordinal>.<language>.<title-slug>[.forced].<ext>`. The ordinal leads because it is the only guaranteed-unique part, and language and title are reduced to an alphanumeric slug — they are metadata inside someone else's file, so they are never allowed to reach the filesystem unfiltered.

## `pnmpeg --preset`

`pnmpeg --preset <name>` selects an encoder preset by name: `standard` (also `x264`), `veryslow`,
`pseudolossless`, `dummy`, `gpu`, `720p`, `480p`. It reads `DB/config/global/presets/<name>.toml`
when that file exists and falls back to the compiled-in table otherwise, so a deployment that has
never written a preset file encodes exactly as it always has. The name becomes a path component and
arrives from a job spec, so anything that is not a plain word is refused before it is joined.

The older boolean flags — `--x264`, `--veryslow`, `--pseudolossless`, `--dummy`, `--gpu`, `--720p`,
`--480p` — still work and now go through the same lookup, so a preset file takes effect whichever
way the preset was named. Exactly one preset may be given per run. The concat tables are not
presets and stay compiled in: they are how an intro or outro is stitched on, not a quality choice.

The preset selected here also decides whether the run adopts a speculative ahead-of-time prefix and
whether it chunks across parallel encoders — read off the preset rather than off the flag it was
reached by, so the two spellings behave identically. A preset file decides both for itself with
`aot` and `chunked`, and a third declaration, `idle`, makes the encode background work: the encode
worker then passes `--aot-busyfile` and `--aot-lockfile`, and pnmpeg feeds its encoder through the
same gate the speculative planners use rather than running it at full speed. See
[WORKER.md](WORKER.md#background-encodes). `--linear-prefix` runs the preset's own filter and encoder arguments, so it
encodes ahead with whatever the preset names — libx264, NVENC, AMF — and requires a preset to be
selected. See [WORKER.md](WORKER.md#parallel-veryslow-encoding). The linear AOT runner enables FFmpeg's
info-level diagnostics and writes its stderr, including libass `fontselect` lines (requested face
and selected font), into pnmpeg's `.run.log` beside `--logfile`. Idle-gated encodes use the same
logging path; diagnostics are drained independently of progress and download feeding.

**Embedded fonts.** Before any run that burns the subtitle in (`--linear-prefix`, `--plan-prefix`,
and the foreground encode — not `--aot-chunk`, joins, Studio or the concat pass), pnmpeg installs
the fonts the source video carries as attachments (`src/lib/mpeg/fonts.rs`). libass only resolves
through system fontconfig: the `ass` filter never sees the attachments of the video it draws on,
so a release whose subtitle kept the source's styles used to be burned in with whatever fontconfig
substituted. Each font attachment is dumped to a path pnmpeg chooses (never the attachment's own
filename tag, which the release controls), checked for an sfnt header and a readable `name` table
(at most 64 MiB), then deduplicated twice: byte-identical to a font already in
`DB/fontconfig/embedded` (files are named `<stem>.<md5>.<ext>`), or every family/full/PostScript
name it answers to is already provided by an installed font, whether that is an operator's `/font`
bucket or the OS's. One new name is enough to keep a font — a static `Roboto Medium` is new even
where a `Roboto` family is installed, because libass matches the requested name. What survives is
written to `DB/fontconfig/embedded` and to `/usr/local/share/fonts/pandora/embedded` (the user
font directory as fallback), and `fc-cache` refreshes that directory before ffmpeg starts. The
collection is permanent: later episodes, other servers and linked nodes all use it. A planner reads
a download that is still growing into a preallocated file, so it first waits — up to ten minutes,
or until cancelled — for the contiguous prefix to pass the first video packet, which is after the
Matroska attachments; a header that never arrives means encoding without the source's fonts, never
reading zeroes as a font. The `.run.log` records one `embedded fonts:` line with the counts and each
installed file and its names, ahead of the `fontselect` lines.

Release encodes invoke pnmpeg with `--lang jpn`. pnmpeg selects the first audio stream tagged
`jpn`; when the input has no such tag, it falls back to the first audio stream instead of failing
the job. This applies to the ordinary, ahead-of-time handoff, and parallel encode paths because all
three use the same resolved audio map. These paths stream-copy AAC and encode other codecs to
AAC. An unreadable codec probe also selects the AAC encoder. Ordinary encodes use the preset's
bitrate, sample rate, and channel options when encoding AAC. The ahead-of-time handoff and
parallel audio passes use 192 kbit/s.

`standard` (and `720p` / `480p`, which are it plus a height cap) puts a keyframe on every HLS
segment boundary: `-force_key_frames expr:gte(t,n_forced*4)`, four seconds being
`hls::SEGMENT_SECONDS`. x264 keeps its own scene-cut keyframes in between. The HLS muxer closes a
segment at the first keyframe at or past each multiple of four seconds, so with one forced exactly
there every segment is 4.004 s at 23.976, where scene cuts alone gave anything from 0.3 to 7 s. A
fixed two-second GOP with scene cuts off (`-g 48 -sc_threshold 0`) evens the segments out as well,
but on clean anime it cost 16-20% more bitrate for the same VMAF/XPSNR against 6-11% for this, because
its keyframes ignore the picture. The option is among the preset's encoder arguments, so the
ahead-of-time encode runs with it and its compatibility key covers it. A preset file sets it with
`force_key_frames` under `[video]`; the chunk encoders drive libx264 directly and cannot apply it.

The file format and its `hardware` tag are described in [WORKER.md](WORKER.md) and
[LINK.md](LINK.md#purpose); reference copies of every built-in live in `presets/`.

## `pnmpeg` Caramel Analysis

Caramel Analysis gives every scene of a source its own CRF, decided from the source alone, without
trial encodes. There is no file-wide CRF: a still dialogue shot, a grainy flashback and a dark fade
in one episode each get their own. The feature extraction, cut detection and model are in
`caramel-kernel/` (see its README for the method). `pnx264::scenes` runs the same decider inside the
chunk encoder, and `src/lib/mpeg/caramel.rs` runs it over a whole file and verifies it.

- **Scenes.** `caramel_kernel::SceneDecider` is fed every frame in display order. Each frame is
  compared with the one before on a quarter-resolution copy, after the previous frame has been given
  the current one's mean and contrast (x264's weighted-prediction gain and offset), so fades and
  flashes are not cuts. A pair is a cut *candidate* on a large histogram distance, a medium one with
  real motion residual, or a motion-compensated residual more than twice the frame's own intra
  residual (a cut between shots that share one palette). A candidate is a cut only when most of the
  frame changed and its residual stands out from the three pairs before it and the two after it, so
  fast action and pose changes are not runs of cuts; a frame's scene is therefore settled two frames
  after it arrives. A cut within `min_scene_frames` (12) of the last is ignored. A scene that runs
  past `max_scene_frames` (48, two seconds) is split and decided again; where nothing changed the
  CRF comes out the same and no switch happens. The first `analysis_frames` (12) of each scene
  decide its CRF, four of them measured in full, so an encoder holds back at most that many frames
  plus two.
- **Estimate.** A model says, per metric, how far the scene's CRF could move from the anchor and
  still score what typical content scores at the anchor. The model is an ensemble of small neural
  networks that draw each metric's curve over CRF — XPSNR, its worst frames, SSIM, VMAF, its worst
  frames, the banding an encode adds (CAMBI) and the bits it costs — from 27 inputs measured on
  the scene's opening (noise σ, fine-detail and residual energy at five noise floors, zero-motion
  and compensated residual, P.910 SI and TI, motion, block-class shares, whether the source is
  deeper than 8 bits). It was trained on encodes of real scenes, and a machine can go on training
  it: [CARAMEL.md](CARAMEL.md) has the lab, the trainer, the rule and the gate,
  `caramel-kernel/README.md` the method and what it measured. The anchor is the CRF for a detailed
  scene: a scene stays there unless it is less detailed than that, and is then raised by the
  model's `gain` times how many CRF of quality it has to spare — the mean of its quality votes, or
  banding's vote where that is lower — up to +6. Only a scene far harder than a detailed one is
  lowered, by 0.5 or 1. The output-resolution prior is added on top; a letterboxed picture is named
  by its 16:9 frame. A raise is scaled by confidence (frames measured, temporal coverage) and
  refused when a second cut fell inside the measured frames (`cut_pairs_within`); a lowering never
  is. The offset is rounded to 0.5. Reports are stamped with `caramel_kernel::model_version()`: the
  installed model's name, else the built-in one's. A build with no built-in model decides with the
  four linear predictors of `caramel-scene-6` (`MODEL_VERSION`) and their unanimity rule (a scene
  moves only when all four agree past a margin, within −4…+4), as does a chunk whose context names
  no model.
- **Presets.** `crf_mode = "caramel-analysis"` in a libx264 preset file makes every encode with it
  per-scene, anchored at its `crf`. Such a preset chunks by default and never runs linear AOT, which
  could not know the scene CRFs. When the job runs linearly anyway (idle-gated, or a fallback), the
  whole file is analysed first and the scenes go to x264 as `zones=<start>,<end>,crf=<crf>/…` in
  `-x264-params`, replacing any `zones` the preset had. Runs at the anchor are left out. Other
  encoders ignore the mode with a warning.
- **Chunks.** With caramel, each chunk encoder runs a `SceneSchedule`: frames go through the decider
  and are held back only until their scene is decided, and the CRF is switched per picture through
  `x264_picture_t.param`, exactly as x264's own zones are applied. A chunk starts a scene at its
  first frame, since nothing before it is visible. The planner writes the decider's settings to
  `parallel-aot/caramel.context` and passes them to every chunk child as the hidden `--aot-caramel`.
  The context names the model (`model=<version>`), so every chunk of an encode decides with the one
  its planner had, whatever is installed meanwhile. It also carries `probe=1`: a scene raised by 3
  CRF or more is test-encoded from its first 24 frames before the raise is used, and pulled back
  when it falls short ([CARAMEL.md](CARAMEL.md#test-encodes-of-far-raises)); such a scene's frames
  are held until those 24 have arrived. Each finished chunk writes `<chunk>.scenes`
  (`start|crf` lines) beside it. A chunk is reused only when that sidecar matches the mode: present
  under caramel, absent otherwise.
- **`--aot-crf <value>`** (hidden). It sets the CRF of AOT chunks: a number (`-12`…`63`),
  `caramel-analysis` (anchored at the preset's CRF), or `caramel-analysis:<crf>` (anchored at
  `<crf>`).
- **`--caramel-report`** analyses the input (`-i`, optionally `--start-frame`/`--frame-count`) with
  the active preset as the anchor (`--aot-crf` overrides it) and writes the JSON report to `-o`, or to
  stdout for `-o -`. Nothing is encoded. Every frame is decoded, split into contiguous segments of at
  least 2400 frames decoded in parallel; each seeks accurately to its first frame. The report lists
  every scene (start, frames, how it started, the pair read as its cut and how many later measured
  pairs also read as cuts, CRF, each metric's vote, contributions, measured features, and for a
  test-encoded raise its `probe`: the CRF the model chose, the target, what the test encode
  measured and the CRF it settled on), the frame-weighted CRF distribution, and the `zones` string
  a linear encode would use. `--caramel-probe` test-encodes far raises with the preset's x264
  settings, as encodes did before the trainer's limits replaced the probes, when the preset encodes
  8-bit with libx264 at the source's size. `--caramel-model-file <path>` decides with the model in that file instead of
  the installed one, without installing it, so a candidate can be set beside the model in use on
  whole episodes; one that reads fast encodes makes a scene's first when its base raised the scene,
or every scene's when it has no base ([CARAMEL.md](CARAMEL.md#fast-encodes)).
- **`--debug`** prints every scene Caramel Analysis settles to stderr as an encode goes, and
  encodes an x264 preset with Caramel Analysis even when it is a fixed-CRF one, so any video can be
  tried with the model:
  ```
  pnmpeg --x264 --debug [--caramel-model-file <path>] -i episode.mkv -o out.mp4 [--ass subs.ass]
  ```
  `--debug` encodes in one pass (`--linear`): the whole file's scenes are decided first, printed in
  the order they play, and applied as x264 zones, instead of chunks encoded side by side. The
  decisions are the same; only chunk boundaries can split a scene differently. `--linear` alone
  does the same for any preset that would otherwise encode in parallel chunks.
  Without `--ass` (on any encode) nothing is burned in: the preset's filter chain runs without its
  `ass=` step, so this also works with an ffmpeg built without libass.
  It starts with `Caramel: model <version>, anchor CRF <crf>`, then one line per scene, e.g.
  `Clip 16:32.0 - 16:34.0 - CRF decision 18.5 (anchor 17, detail +1.62)`, or for a raise that was
  test-encoded `… - CRF decision 21 (…) - verifying 21... 40.12 dB against 40.80 dB - new CRF
  decision 20.5` (`kept` when it held). A raise shrunk because the source's raises have been
  falling short says `source distrusted, lowered to <crf>` ([CARAMEL.md](CARAMEL.md#sources-whose-raises-fall-short)).
  `detail` is how many CRF of ease the scene has over a detailed one, `banding` when banding's vote
  held the raise back. A summary line ends the scene pass. With
  `--caramel-report`, the same lines are printed while the report is made. `--caramel-model-file`
  also works on an encode: that process decides with the file's model, nothing is installed.
- **`--caramel-verify <auto|crf,crf,…>`** (with `--caramel-report`) also encodes up to six 4 s clips
  from the scenes moved furthest from the anchor, taken in turn from below and above it so both
  directions get measured (one side fills the remaining slots when the other runs out). With
  `spread` in the list (`spread,15,19,23,27`) it takes 24 scenes at even steps through the video
  instead, whatever the model did with them: over a ladder of CRFs that is ground truth for the
  source, the CRF each scene should have had. Each is encoded at its scene CRF and at every listed
  fixed CRF (`auto` means the anchor), using libx264 with the preset's preset, tune and x264 params,
  and compared against the source with ffmpeg's `ssim` and `psnr` filters, and with `xpsnr` when
  the ffmpeg has it (7.1 and later). Besides the per-clip means and minima, each clip reports
  `ssim_db`, `xpsnr` and `xpsnr_low` — the figures the model's votes are fitted to — over the
  frames after its first, which is a keyframe the whole encode would not have there. Both passes seek
  accurately to the scene's first frame and take the same frame count, and frames are paired by
  their index in the clip rather than by timestamp (Matroska's millisecond timestamps pair some
  23.976 fps frames with their neighbours). The encode renumbers its frames too, so irregular
  source timestamps cannot make it repeat or drop one, and the measurement is told to read only
  the clip's span of the source, so a clip costs the same wherever in the file it is. A source
  deeper than 8 bits is compared at 10 (`reference_bit_depth` in the report): the encode is raised
  to it rather than the source brought down, because bringing it down dithers it and the encode is
  then marked down for not reproducing the dither, by 1 to 2 dB of XPSNR from CRF 18 up. The pooled
  totals give the adaptive strategy's bitrate saving against each fixed CRF. Scratch files go in a
  hidden directory beside the output and are removed afterwards. `--cancelfile` is checked before
  each clip.
- **`--caramel-lab`** measures scenes of the input for the model's dataset: each is encoded at
  several CRFs with the preset's x264 settings — video only, no subtitles — and measured against
  the source with XPSNR, SSIM, VMAF and CAMBI. Samples are appended to `-o`, a JSON-lines file;
  the other `.jsonl` files beside it say which kinds of scene are already known. `--lab-scenes`,
  `--lab-crfs`, `--lab-points`, `--lab-workers`, `--lab-deband-crfs`, `--lab-source` and
  `--lab-series` are described
  in [CARAMEL.md](CARAMEL.md#the-lab-pnmpeg---caramel-lab). `--lab-verify <decisions>` measures the
  raised and doubtful scenes of an encode of the input instead, from the `<output>.caramel-decisions`
  that encode wrote, each with a verdict
  ([CARAMEL.md](CARAMEL.md#verifying-an-encodes-decisions)); `--caramel-model-file` decides the
  lab's analysis with that file's model. Exit 0 done, 3 cancelled, 1 failed.
- **`--caramel-train`** trains a model on the dataset directory given as `-i`, prints a JSON report
  of what it scored on series it was not trained on, and writes the candidate to `-o` (`-` for
  none). Exit 0 when the candidate may replace the model in use, 4 when it may not, 1 on an error;
  `--train-install` installs an accepted one under `DB/caramel/models/` and points
  `DB/caramel/active` at it. See [CARAMEL.md](CARAMEL.md#training-pnmpeg---caramel-train).

## `pnmpeg` image watermark

`--logo <file>` composites a picture over every frame, appended to whatever `-vf` chain the preset
already produces so it lands after any scaling that chain does. `--logo-position` is one of the nine
anchors (`top-left` … `bottom-right`, default `top-right`), `--logo-margin` the pixels from the edges
it is anchored to, `--logo-opacity` its alpha as 1-100, and `--logo-width` its width as a percentage
of the output frame — omitted keeps the image's own pixel size, and it is the only one of the five
that costs an `ffprobe`. Positions use ffmpeg's `W`/`H`/`w`/`h` variables, so one setting is correct
at every resolution.

The picture arrives through the `movie` source filter rather than a second `-i`: a simple filtergraph
takes one decoder input, and a real input would mean rewriting every preset's `-map` arguments.
`eof_action=repeat:shortest=0` keeps a still image on screen for the whole episode rather than ending
the encode at frame one, and the chain's own `format=` is restated after the overlay because
`overlay` given an alpha overlay negotiates an alpha format for the main input too — on a 10-bit
chain that measured as `yuva420p`, which adds a layer no release wants, drops the video to 8 bits, and
makes libx265 refuse the stream. A preset chain that declares no `format=` is pinned to `yuv420p`,
which is what the overlay would have produced anyway minus the alpha; **a preset file that wants
10-bit has to declare its `format=`**, as it already had to for the encoder to receive it.

A `--logo` naming a file that is not there is logged and skipped rather than fatal: the run still has
a release to produce. The same flags reach every encode path — the foreground encode, the speculative
linear prefix, and the parallel chunk decoders — and the logo is part of the AOT compatibility key, so
a prefix speculated without one is never adopted by an encode that wants it.

## `pnmpeg` intro/outro concat mode

`pnmpeg --concat --input <episode.mp4> [--intro-dir <group-folder>] [--outro-dir <group-folder>] --output <video.mp4>` discovers the retained variants in each group folder it is given. If one has the same H.264/AAC concat properties as the encoded episode (dimensions, pixel format, sample aspect ratio, frame rate, sample rate, and channel count), it is joined with video/audio stream copy. Otherwise, only the best source variant is transcoded to those properties as `pnmpeg_compat_<signature>.mp4` in that group folder; the retained variant is then stream-copied and automatically reused by later compatible encodes. Existing `/touchintro` and `/touchoutro` variants remain untouched.

Both ends are optional and independent: an empty or absent `--intro-dir` or `--outro-dir` simply
contributes nothing. One run handles both, writing an ffconcat list of intro, episode, outro in that
order, so an episode with both is a single stream-copy mux rather than two passes over the same
bytes. `--intro-preset` names the preset any transcode is done with and is required whenever either
folder is given; one preset serves both, because the episode they are joined to is the same file.

AV1 sequence headers can disagree beyond the probed fields, so an AV1 candidate is stream-copied
with the episode and decoded across the boundary before it is trusted. The pair is built in the
order it will actually play — variant before the episode for an intro, after it for an outro — since
it is the transition itself that is being tested.

The frame total reported for this pass is the sum of every joined file's own
`-count_packets` count. ffmpeg is handed an ffconcat list here rather than a media file, and a list
is not something `ffprobe` can count without `-f concat`, so the files behind the list are what get
counted — counting the argument returned nothing and scored the whole pass as `frame / 0`, with no
percentage and no ETA. A zero total is logged as a `WARNING` in the run log for the same reason.

`intros.toml` and `outros.toml` map group names directly to these folders. `pndc` startup migrates legacy file-array intro groups into per-group folders before workers start; `outros.toml` was born in the folder format and is never migrated.

## `pnmpeg` Pandora Studio mode

`pnmpeg --studio --input <manifest.json> --output <video.mp4>` renders a file-backed Pandora Studio snapshot through the normal pnprotocol progress/cancel/log path. The JSON manifest supplies ordered ffconcat video inputs, stable audio tracks, source kind, video preset, total FPS/duration, and an optional preview window.

- Encode-kind full renders use video stream copy and AAC audio; preview windows always use the Dummy libx264 preset.
- Backup-kind full renders use the selected Standard/VerySlow/GPU/PseudoLossless/Dummy video settings without subtitle or concat filters.
- Insert tracks are delayed and mixed over base audio. Override tracks additionally mute base audio for their clipped placement intervals. Duck tracks lower every other source to their configured target percentage, with symmetric fade-down/fade-up times clamped to half the duck track duration; overlapping duck envelopes multiply. A source with no audio receives duration-matched stereo silence.
- Every track applies its cumulative start/end cuts and own 0-500% volume, is normalized to 48 kHz stereo, mixed with a limiter, and clipped to the video or preview duration.
- Preview input seeking is applied before the concat source and track trims/delays are made relative to the preview window. Invalid manifests and concat-list failures exit nonzero so the worker reports failure rather than uploading a missing output.

## `ffmpeg` preview screenshots

`/smartcode exp` uses `lib::mpeg::preview::ffmpeg_screenshot` through the probe worker after the normal download/cache path finishes. For each selected TS line midpoint it runs one bounded ffmpeg frame extraction with subtitles burned in:

`ffmpeg -y -ss <seconds> -copyts -i <input> -vf subtitles=f=<subtitle.ass>:fontsdir=<work/fonts> -frames:v 1 -update 1 <out.png>`

The worker stages fonts referenced by the merged ASS from `DB/fontconfig/<server_id>` and `DB/fontconfig/global` into one `work/fonts` directory for libass. The overlay/watermark is drawn afterward with `src/lib/image/`. `/cfont` stores the requested watermark font in `DB/config/<server_id>/preview.toml`; the default requested face is `Gandhi Sans Bold`, which must be installed with `/font` if the operator wants that exact font. If no configured/default face resolves, rendering uses the embedded Liberation Mono fallback.

## `pnass` flags

Always emits a pnprotocol negotiation line on stdout (`PNprotocol:PNdc@0.1.1@1:PNass@0.1.1@1:PNass` by default; `--negkey` / `--negotiator` / `--negver` override the three pieces). Emits line-length warnings as protocol opcode `4` (one per warning event, with grouping for consecutive events — see [pnass line-length check](#pnass-line-length-check)). Every abort — incompatible PlayRes ratios, an output left with no dialogue lines, a malformed `--inject` invocation, an unwritable output — emits its reason as protocol opcode `2` and then exits `1`. `run_tool` discards tool stderr, so that emission is the only copy of the reason a caller can report.

- `--input <path>` / `--output <path>` — required. Reads via `SubstationAlpha::load(path, true)` (adv_parsing — events get parsed Override blocks), writes via `dump_to_file`.
- `--merge <path>` — optional secondary ASS to merge into `--input`. When set, the intersection of TL/TS style names drives a per-style rename of the secondary (TL styles stay intact), then TS's styles and events are appended after TL's. See [pnass `--merge` semantics](#pnass---merge-semantics).
- `--inject <path> --duration-centiseconds <N>` — injects a server watermark after the main subtitle using the same resolution and style-collision checks as `--merge`. Watermark events append after main events; `[all]` Effect spans `0:00:00.00` through the supplied duration, while `[precise]` and other/empty Effects retain their own timings.
- `--set-layer <N>` — when set, walks every `Event` and assigns `layer = N`.
- `--smart-layer <N>` — sign-aware layer normalization for smartcode: only events whose style name does not contain `Sign` and whose parsed text contains only raw text plus basic bold/italic/underline/strikeout overrides get `layer = N`; events with positioning, drawings, clips, colours, transforms, reset tags, etc. keep their original layer.
- `--split-signs <path>` — split sign-style events (style name contains `Sign`) from `--input` into a separate ASS at `<path>`, leaving non-sign events in `--output`; used by smartcode when the repo has TL but no TS.
- `--logfile <path>` — optional write-through run log (`lib::logging::tool::ToolLog`): one timestamped line per step (input/secondary load with their event counts, injection timings, merge result, warning scan, write, done) plus a line for any error path, flushed as it happens rather than buffered to the end, because the run worth reading is the one that never finishes. Parent directories are created. `PNASS_INJECT` passes `DB/work/<job_id>/log/PNass_Inject<job_id>.log`; the other pnass specs do not set it yet.
- `--wrap-style <dont_touch|0|1|2|3>` — controls whether `ScriptInfo.wrap_style` is forced during pnass output. Missing/`dont_touch` preserves the loaded value; numeric values force that WrapStyle. `/configure` and `/edit` store this per server.
- `--title <S>` — optional. When provided, overwrites `ScriptInfo.title`. When absent, the loaded title is preserved.
- The other `ScriptInfo` fields (`ScriptType`, `ScaledBorderAndShadow`, `PlayResX/Y`, `YCbCr Matrix`, `LayoutResX/Y`) only get default-filled if they were missing/zero in the loaded file. `LayoutResX/Y` defaults to `PlayResX/Y` (not 1920/1080). `WrapStyle` is not forced unless `--wrap-style` is numeric.
- `--negkey` / `--negotiator` / `--negver` — protocol negotiation overrides. Default `negotiator`/`negver` are `"PNass"` / `"0.1.1"`; default `negkey` is `"PNassCLI"`. The worker's injection spec uses `PNassEffects`.

Exit non-zero on `dump_to_file` failure.

## `pnass` line-length check

After loading with `adv_parsing=true`, pnass walks every `Event` and emits warnings for visible text lines longer than 50 characters. The check uses libkagami's parsed structure directly, not a regex on raw bytes.

- For each event, the `text.data: Vec<ASSText>` is walked. Override block contents are skipped (only `ASSText::RawText` segments contribute to visible length). Inside a `RawText`, the text is split on `\N` (hard line break) and each segment is measured.
- Drawing-mode events are skipped: any event whose `text.data` contains `ASSText::Override(ASSOverride::P(1))` is ignored.
- For each long segment, a warning is emitted via `pn_emit!` with opcode `4` and two leaves: `"{event_number}: {visible line}"` for the first warning of a run; the rest of the run collapses into `"N more similar warnings"` emitted once at the end of the run (or per-event if the run never repeats).
- A "run" is a contiguous block of events that each emit at least one warning; a non-warning event or EOF flushes the current run.

Consumed by pnass-driven flows such as `/merge` / `/smartcode`; `/job` no longer runs pnass, so it does not surface line-length warnings.

## libkagami override-block parsing

ASSLine parser (`from_str_store` / `FromStr::from_str` in `src/libkagami/tags/mod.rs`) follows Aegisub's override-block rules. Used by `pnass` when `adv_parsing=true` is passed to `SubstationAlpha::load`.

Font name reads use `libkagami::core::cached_normalized_font_names`: an in-memory, process-lifetime cache keyed by path metadata `(mtime, len)`. It stores normalized font names and is shared by release font lookup and `/fontcheck`; directory enumeration itself is intentionally uncached.

- `\{` is always a literal `{` — never starts an override block.
- `\}` is literal `{`/`}` outside a block; inside a block, closes it.
- A bare `{` opens an override block; the matching `}` (depth-back-to-zero) closes it. Contents are parsed as `ASSOverride` tags + literal text segments.
- A bare `{` appearing inside an existing block invalidates the entire block: the outer `{` and its matching `}` are dropped, yielding an empty event.
- A lone `{` (no matching `}` to end of string) is a literal `{` (look-ahead via the `find_block_end` helper).
- Raw text outside blocks and inside blocks (around tags) is `ASSLine::RawText(String)`. Override tags are `ASSLine::Override(ASSOverride::*)`.

## Tool run logs

Every tool now writes a **run log**: `ToolLog` in `src/lib/logging/tool.rs`, one line per step with the elapsed time since the tool started, each written *and flushed* as it happens. `LoggingHandle` buffers 5000 bytes and only ever held the subprocess transcript, so a tool that hung left nothing at all on disk — which is exactly what made a stalled encode unreadable. A run log that simply stops names the step that never returned.

`ToolLog::beside(logfile)` derives `<name>.run.log` next to the tool's existing `--logfile` transcript, so pnmpeg and pncurl gained one without a new `CliParam`. pnass and pnp2p take `--logfile` directly (pnass has no subprocess transcript; pnp2p had no log at all).

- **pnmpeg** → `PNmpeg_*<job_id>.run.log`. Args and mode, intro/outro preparation (which may transcode), the resolved logo and its frame width, `select_subinput`, the framerate/samplerate compatibility probe, preset parameter count, the audio-language probe, **every `ffprobe -count_packets` with its duration** — a full demux of the input, the longest thing that runs before ffmpeg exists — then `handing off to ffmpeg`, `spawning ffmpeg`, the **first progress frame**, and the terminal warning/done/fail/cancel. Everything before "first ffmpeg progress" is setup a stalled run never got past.
- **pnp2p** → `PNp2p*<job_id>.log`. Args, client initialisation, probe start/result count, the selection being downloaded, and the terminal result. Previously the torrent path wrote nothing to the job directory, so a stuck download and a download that never started were indistinguishable.
- **pncurl** → `PNcurl*<job_id>.run.log`. Args, which mode started (scrape / direct / drive upload), and its outcome.
- **pnass** → `PNass_Inject<job_id>.log`. See [`pnass` flags](#pnass-flags).

## Video output identifier

Newly generated videos carry `SubstitutePandoraIdentifier - <label>` in their container
metadata. MP4/Matroska use `comment`; MPEG-TS HLS segments use `service_name`. The prefix is
fixed so existing detection commands continue to work.

On the main node, `/signature text:<label>` (hard Witch rank 4) sets the deployment-wide label;
`/signature` shows it. The default remains `Evillja Cloud Solutions`. The label is a non-empty,
single line of at most 128 Unicode characters without control characters, persisted in
`DB/config/global/environment/signature.pandora` and read on output without a restart.

Pandora Mini always uses its own `link_node_name`, even if its working directory was copied from
the coordinator. The worker passes that identity to child tools through `PANDORA_VIDEO_NODE_LABEL`,
including when Mini mode came from `pndc --mini` rather than `env.pandora`.

The shared output arguments apply the credit after preset options, including custom presets,
Studio renders and joined outputs. Parallel and ahead-of-time final muxes apply the same credit.
Direct HLS output uses the producer's label too; broker remuxing preserves an existing Pandora
identifier from the source rather than replacing a Mini node's credit with the coordinator's.
This changes metadata only, with no visible text added to the picture. Existing files, cached
releases and unmodified backup uploads are not rewritten.
