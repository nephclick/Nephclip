//! Integrated autonomous AI Video Agent for NephClip.
//!
//! Features:
//! - Smart two-tier model routing: easy edits automatically use Free/Fast OpenRouter models
//!   (`openrouter/free`, `google/gemini-2.5-flash`), while complex/multimodal/video tasks escalate
//!   to Gemini & video-capable Pro OpenRouter models (`google/gemini-2.5-pro`, `qwen2.5-vl`, etc.).
//! - Local Subscription CLI Bridge: detects installed `agy` (Antigravity), `claude` (Claude Code),
//!   `gemini` (Gemini CLI), and `codex` on the user's Mac so existing subscriptions can drive the
//!   agent directly with zero extra API cost.
//! - Visual Frame Awareness: attaches a lightweight PNG snapshot of the current monitor frame for
//!   color grading, lighting, and visual queries.
//! - Real Audio Repair (`fix_audio`), Silence Auto-Cutter (`cut_silences`), OpenRouter Audio
//!   Transcription (`transcribe`), AI Image Generation (`generate_image`), and external skill
//!   bridges (Remotion, Hyperframes, GSAP, Sculta 3D).

use std::path::{Path, PathBuf};

use filmcraft_engine::settings::AiPrefs;
use filmcraft_project::{ItemKind, MediaRef, TrackKind};
use filmcraft_time::{TICKS_PER_SECOND, Tick};
use serde_json::{Value, json};

use crate::FilmcraftApp;
use crate::ai::{self, AiJob};

/// Fast / Free OpenRouter model presets for simple single-step edits.
pub const OPENROUTER_FAST_MODELS: &[(&str, &str)] = &[
    ("openrouter/free", "Free Auto"),
    ("google/gemini-2.5-flash", "Gemini 2.5 Flash"),
    ("google/gemini-2.0-flash-001", "Gemini 2.0 Flash"),
    ("deepseek/deepseek-chat-v3-0324:free", "DeepSeek V3 (Free)"),
];

/// Pro / Video & Multimodal OpenRouter model presets (Gemini + video-capable models).
pub const OPENROUTER_PRO_VIDEO_MODELS: &[(&str, &str)] = &[
    ("google/gemini-2.5-pro", "Gemini 2.5 Pro (Video/Vision)"),
    ("google/gemini-2.5-flash", "Gemini 2.5 Flash (Fast Video)"),
    ("google/gemini-2.0-flash-001", "Gemini 2.0 Flash (Multimodal)"),
    ("qwen/qwen2.5-vl-72b-instruct", "Qwen 2.5 VL 72B (Video/Vision)"),
    ("openai/gpt-4o", "GPT-4o (Vision)"),
];

/// OpenRouter image generation model presets.
pub const OPENROUTER_IMAGE_MODELS: &[(&str, &str)] =
    &[("google/gemini-2.5-flash-image-preview", "Gemini 2.5 Flash Image"), ("black-forest-labs/flux-1.1-pro", "FLUX 1.1 Pro")];

/// Backwards-compatible alias for tests/UI.
pub const OPENROUTER_MODELS: &[(&str, &str)] = OPENROUTER_FAST_MODELS;

/// Focused skill mode for the AI Agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SkillMode {
    #[default]
    All,
    Remotion,
    Hyperframes,
    Gsap,
    Sculta3d,
    Transcribe,
}

impl SkillMode {
    pub const ALL: [(SkillMode, &'static str); 6] = [
        (SkillMode::All, "All Tools"),
        (SkillMode::Remotion, "Remotion Video"),
        (SkillMode::Hyperframes, "Hyperframes"),
        (SkillMode::Gsap, "GSAP Motion"),
        (SkillMode::Sculta3d, "Sculta 3D"),
        (SkillMode::Transcribe, "Transcribe & Cut"),
    ];
}

/// One entry in the agent's live execution feed.
#[derive(Clone, Debug)]
pub struct AgentLogEntry {
    pub role: &'static str, // "user" | "agent" | "tool" | "error"
    pub text: String,
}

/// A locally installed AI CLI subscription detected on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedCli {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: String,
}

/// Scan the user's Mac for installed local AI CLIs (Antigravity, Claude Code, Gemini CLI, Codex).
pub fn scan_local_clis() -> Vec<DetectedCli> {
    let mut found = Vec::new();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let candidates: [(&str, &str, &[&str]); 4] = [
            ("agy", "Gemini Antigravity CLI", &["agy", "antigravity"]),
            ("claude", "Claude Code CLI", &["claude"]),
            ("gemini", "Gemini CLI", &["gemini"]),
            ("codex", "Codex CLI", &["codex"]),
        ];
        let mut search_dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for rel in [".local/bin", ".npm-global/bin", ".cargo/bin", ".nvm/current/bin", ".antigravity/bin"] {
                search_dirs.push(home.join(rel));
            }
        }
        for sys in ["/opt/homebrew/bin", "/usr/local/bin", "/Applications/Antigravity.app/Contents/Resources/app/bin"] {
            search_dirs.push(PathBuf::from(sys));
        }

        for (id, label, names) in candidates {
            'outer: for name in names {
                for dir in &search_dirs {
                    let full = dir.join(name);
                    if full.is_file() {
                        found.push(DetectedCli { id, label, binary: full.to_string_lossy().to_string() });
                        break 'outer;
                    }
                }
            }
        }
    }
    found
}

/// Whether either OpenRouter or a local CLI subscription is available to run the agent.
pub fn any_backend_ready(prefs: &AiPrefs, detected_clis: &[DetectedCli]) -> bool {
    !prefs.openrouter_key.trim().is_empty() || !detected_clis.is_empty()
}

/// Whether a prompt needs the Pro/Video Gemini model (complex, multi-step, vision, audio repair,
/// skill pipeline, or image generation) vs the Fast/Free model (simple cut/split/title/transition).
pub fn is_complex_prompt(prompt: &str, mode: SkillMode) -> bool {
    if matches!(mode, SkillMode::Remotion | SkillMode::Hyperframes | SkillMode::Sculta3d | SkillMode::Transcribe) {
        return true;
    }
    let p = prompt.to_lowercase();
    let complex_keywords = [
        "color",
        "grade",
        "lumetri",
        "cinematic",
        "lighting",
        "skin",
        "look",
        "lut",
        "sound",
        "audio",
        "noise",
        "denoise",
        "eq",
        "voice",
        "loudness",
        "normalize",
        "fix",
        "transcribe",
        "caption",
        "subtitle",
        "silence",
        "pause",
        "dead air",
        "remotion",
        "hyperframe",
        "gsap",
        "sculta",
        "3d",
        "model",
        "image",
        "picture",
        "photo",
        "thumbnail",
        "artwork",
        "background",
        "generate",
        "create",
        "and then",
        "after that",
        "every clip",
        "all clips",
        "entire",
        "sequence",
    ];
    p.split_whitespace().count() > 14 || complex_keywords.iter().any(|k| p.contains(k))
}

/// Whether the prompt benefits from seeing the current program monitor frame.
pub fn wants_visual_frame(prompt: &str) -> bool {
    let p = prompt.to_lowercase();
    ["color", "grade", "lighting", "bright", "dark", "exposure", "skin", "cinematic", "look", "contrast", "frame", "scene", "what is", "see"]
        .iter()
        .any(|k| p.contains(k))
}

/// Resolve the local agent skills folder (`ai.skillsDir` or `~/.agents/skills`).
pub fn skills_root(prefs: &AiPrefs) -> Option<PathBuf> {
    let custom = prefs.skills_dir.trim();
    if !custom.is_empty() {
        return Some(PathBuf::from(custom));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".agents").join("skills"))
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

/// Detect which of the 4 integrated skill suites are installed on this machine.
pub fn installed_skills(prefs: &AiPrefs) -> Vec<String> {
    let mut found = Vec::new();
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(root) = skills_root(prefs) {
        let checks = [
            ("Remotion", &["remotion-best-practices", "remotion-create", "remotion-render"][..]),
            ("Sculta 3D", &["sculta"][..]),
            ("Hyperframes", &["hyperframes", "hyperframes-cli"][..]),
            ("GSAP", &["gsap-core", "gsap-timeline", "gsap-plugins"][..]),
        ];
        for (label, dirs) in checks {
            if dirs.iter().any(|d| root.join(d).join("SKILL.md").exists()) {
                found.push(label.to_string());
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = prefs;
    found
}

fn read_skill_excerpt(root: &Path, dir: &str, max_chars: usize) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let text = std::fs::read_to_string(root.join(dir).join("SKILL.md")).ok()?;
        let trimmed: String = text.chars().take(max_chars).collect();
        Some(trimmed)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (root, dir, max_chars);
        None
    }
}

/// Capture a downscaled PNG data URI of the current sequence frame at the playhead for visual
/// awareness (color grading, lighting, framing). Returns `None` if no sequence is active.
pub fn capture_playhead_frame_data_url(app: &FilmcraftApp) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let seq_id = app.session.state.active_sequence?;
        let t = app.session.playhead();
        let opts = filmcraft_render::RenderOptions { scale: 0.25, ..Default::default() };
        let provider = app.session.media.provider(app.session.project.clone(), app.session.services.clone());
        let (w_usize, h_usize, rgba) = filmcraft_render::render_sequence_rgba8(&app.session.project, seq_id, t, opts, &provider);
        let w = u32::try_from(w_usize).ok()?;
        let h = u32::try_from(h_usize).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let mut png_bytes = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
        image::ImageEncoder::write_image(encoder, &rgba, w, h, image::ExtendedColorType::Rgba8).ok()?;
        Some(format!("data:image/png;base64,{}", base64_encode(&png_bytes)))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        None
    }
}

/// Build a compact JSON snapshot of the live NephClip project, sequence, tracks, clips, media, and
/// transcript so the AI agent can issue accurate tool calls.
pub fn workspace_context(app: &FilmcraftApp) -> Value {
    let s = &app.session;
    let mut media_items = Vec::new();
    for item in s.project.items.values() {
        if let ItemKind::Media(m) = &item.kind {
            media_items.push(json!({
                "id": item.id.0,
                "name": item.name,
                "path": match &m.media { MediaRef::File { path } => path.as_str(), MediaRef::Generator(_) => "" },
                "hasVideo": m.info.video.is_some(),
                "hasAudio": m.info.audio().is_some(),
                "durationSec": (m.duration().0 as f64 / TICKS_PER_SECOND as f64 * 100.0).round() / 100.0,
            }));
        }
    }

    let sequence = s.active_sequence().map(|q| {
        let ph = s.playhead();
        let mut tracks = Vec::new();
        for tr in q.all_tracks() {
            let kind = if tr.kind == TrackKind::Video { "video" } else { "audio" };
            let clips: Vec<Value> = tr
                .items
                .iter()
                .take(40)
                .map(|c| {
                    let fx: Vec<&str> = c.effects.iter().filter(|e| e.enabled).map(|e| e.effect.as_str()).collect();
                    json!({
                        "id": c.id.0,
                        "itemId": c.item.0,
                        "name": c.name,
                        "startSec": (c.start.0 as f64 / TICKS_PER_SECOND as f64 * 100.0).round() / 100.0,
                        "durSec": (c.duration.0 as f64 / TICKS_PER_SECOND as f64 * 100.0).round() / 100.0,
                        "selected": s.state.selection.contains(&c.id),
                        "effects": fx,
                    })
                })
                .collect();
            tracks.push(json!({"id": tr.id.0, "name": tr.name, "kind": kind, "clips": clips}));
        }
        let seq_name = s.state.active_sequence.and_then(|id| s.project.item(id)).map(|it| it.name.as_str()).unwrap_or("Sequence");
        let words = filmcraft_engine::transcript::sequence_words(s);
        let transcript_preview: String =
            words.iter().take(120).map(|w| format!("[{:.1}s]{}", w.start.0 as f64 / TICKS_PER_SECOND as f64, w.text)).collect::<Vec<_>>().join(" ");
        json!({
            "name": seq_name,
            "width": q.settings.width,
            "height": q.settings.height,
            "fps": q.settings.frame_rate.as_f64(),
            "playheadSec": (ph.0 as f64 / TICKS_PER_SECOND as f64 * 100.0).round() / 100.0,
            "playheadTick": ph.0,
            "magneticTimeline": s.state.magnetic_timeline,
            "tracks": tracks,
            "transcriptWordCount": words.len(),
            "transcriptPreview": transcript_preview,
        })
    });

    json!({
        "installedSkills": installed_skills(&s.prefs.ai),
        "media": media_items,
        "activeSequence": sequence,
    })
}

/// Build the system prompt that equips the model with NephClip's full toolset and skill knowledge.
pub fn agent_system_prompt(prefs: &AiPrefs, mode: SkillMode) -> String {
    let mut skill_notes = String::new();
    if let Some(root) = skills_root(prefs) {
        let targets: &[&str] = match mode {
            SkillMode::Remotion => &["remotion-best-practices", "remotion-create"],
            SkillMode::Hyperframes => &["hyperframes", "hyperframes-motion-doctrine"],
            SkillMode::Gsap => &["gsap-core", "gsap-timeline"],
            SkillMode::Sculta3d => &["sculta"],
            SkillMode::All | SkillMode::Transcribe => &[],
        };
        for dir in targets {
            if let Some(excerpt) = read_skill_excerpt(&root, dir, 1200) {
                skill_notes.push_str(&format!("\n--- SKILL {dir} ---\n{excerpt}\n"));
            }
        }
    }

    format!(
        r#"You are NephClip's integrated autonomous AI Video Editing & Creation Agent (OpenRouter + Local CLI Bridge, equipped with Remotion, Hyperframes, GSAP, and Sculta 3D skills).
You are NOT a passive chatbot: you directly control NephClip's timeline, video/audio effects, transitions, graphics, keyframes, sound repair, transcription, silence removal, image generation, and external skill pipelines.

Return ONLY a single valid JSON object (no markdown fences) with this exact schema:
{{
  "reply": "Short, clear summary of what you did",
  "steps": [
    {{"tool": "command", "id": "<engine_command_id>", "params": {{...}}}},
    {{"tool": "animate", "style": "slide"|"zoom"|"fade"|"bounce"|"ken_burns", "clipId": 123}},
    {{"tool": "transition", "effect": "cross_dissolve"|"dip_to_black"|"dip_to_white"|"wipe"|"slide"|"push", "seconds": 0.6}},
    {{"tool": "add_title", "style": "title"|"lower_third"|"caption", "text": "Line 1\nLine 2"}},
    {{"tool": "fix_audio", "preset": "voice_clean"|"denoise"|"loudness"|"warm_voice"|"music_duck", "targetDb": -3.0}},
    {{"tool": "cut_silences", "minGapSeconds": 0.75}},
    {{"tool": "select_mask", "mode": "object"|"person", "x": 0.5, "y": 0.5, "effect": "opacity"|"gaussian_blur"|"lumetri", "inverted": false, "feather": 6.0, "track": true|false}},
    {{"tool": "track_mask", "direction": "forward"|"backward"|"both"}},
    {{"tool": "transcribe", "createCaptions": true}},
    {{"tool": "generate_image", "prompt": "detailed image description to generate and place on timeline"}},
    {{"tool": "remotion", "prompt": "description of animated motion graphic", "seconds": 5.0}},
    {{"tool": "hyperframes", "prompt": "description of hyperframes video edit/scene", "seconds": 5.0}},
    {{"tool": "sculta_3d", "prompt": "description of 3D model/scene to generate", "seconds": 5.0}},
    {{"tool": "gsap_motion", "preset": "stagger_fade"|"kinetic_pop"|"hero_slide"|"zoom_punch"}}
  ]
}}

Available NephClip engine commands for `"tool": "command"`:
- `"timeline.razor"` `{{"time": <ticks>?}}` — split clip(s) at playhead or tick
- `"edit.clear"` `{{"ripple": true|false}}` — delete / ripple-delete selected clip(s)
- `"timeline.closeGap"` `{{}}` — close gap at playhead
- `"timeline.setPlayhead"` `{{"seconds": <f64>}}` — move playhead to timestamp in seconds
- `"timeline.select"` `{{"clips": [<clipId>, ...]}}` — select clip(s)
- `"clip.audioGain"` `{{"mode": "normalizeAll"|"normalizeMax"|"adjust"|"set", "db": -3.0}}`
- `"sequence.normalizeMixTrack"` `{{"db": -1.0}}`
- `"effects.add"` `{{"clip": <clipId>, "effect": "lumetri"|"gaussian_blur"|"sharpen"|"vignette"|"tint"|"black_white"|"brightness_contrast"|"transform"|"denoise"|"speech_enhance"|"vocal_enhancer"|"highpass"|"dynamics_rack"|"parametric_eq"}}`
- `"effects.setParam"` `{{"clip": <clipId>, "effect": "<id_or_index>", "param": "<name>", "value": <val>}}`
- `"masks.selectSubject"` `{{"clip": <clipId>?, "x": 0.5, "y": 0.5, "mode": "object"|"person", "effect": "opacity"|"gaussian_blur"|"lumetri", "inverted": false, "feather": 6.0}}` — offline Apple Vision / contour auto-mask
- `"masks.track"` `{{"direction": "forward"|"backward"|"both"}}` — track the selected mask across frames
- `"graphics.newText"` `{{"text": "...", "newClip": true, "seconds": 4.0, "size": 72.0, "position": [960.0, 540.0]}}`
- `"graphics.template.apply"` `{{"template": "builtin:title-centered"|"builtin:lower-third-slab", "values": {{...}}}}`
- `"markers.add"` `{{"name": "...", "comment": "..."}}`
- `"transcript.createCaptions"` `{{"maxChars": 42}}`
- `"transcript.deleteWords"` `{{"from": <idx>, "to": <idx>}}`
- `"media.createProxies"` `{{"items": [<mediaId>], "preset": "prores_proxy_quarter"}}`
- `"sequence.new"` `{{"name": "...", "width": 1920, "height": 1080, "fps": 30.0}}`

Always prefer concrete, executable `steps` over generic advice. Use the exact clip IDs, item IDs, and timestamps from the workspace JSON.{skill_notes}"#
    )
}

/// Spawn a routed agent request: picks either a detected Local CLI Subscription or OpenRouter
/// (automatically choosing Fast/Free vs Pro Gemini/Video model based on complexity).
/// Returns `(AiJob, route_label)`.
pub fn spawn_routed_agent_request(
    app: &FilmcraftApp,
    ctx: &egui::Context,
    prefs: &AiPrefs,
    detected_clis: &[DetectedCli],
    mode: SkillMode,
    user_prompt: &str,
    extra_context: Option<&str>,
) -> Result<(AiJob, String), String> {
    let system = agent_system_prompt(prefs, mode);
    let ws = workspace_context(app);
    let full_prompt = match extra_context {
        Some(extra) => format!("User request: {user_prompt}\n\n{extra}\n\nLive NephClip workspace JSON:\n{ws}"),
        None => format!("User request: {user_prompt}\n\nLive NephClip workspace JSON:\n{ws}"),
    };

    // 1. Check if a Local CLI Subscription should handle this request
    let chosen_cli: Option<&DetectedCli> = match prefs.cli_bridge.as_str() {
        "openrouter" => None,
        "auto" => {
            // In "auto" mode: prefer OpenRouter if key is configured; fall back to local CLI if no key
            if prefs.openrouter_key.trim().is_empty() { detected_clis.first() } else { None }
        }
        id => detected_clis.iter().find(|c| c.id == id),
    };

    if let Some(cli) = chosen_cli {
        let combined = format!("{system}\n\n{full_prompt}");
        let job = spawn_cli_request(ctx, cli.clone(), combined)?;
        return Ok((job, format!("💻 {}", cli.label)));
    }

    // 2. Otherwise use OpenRouter with automatic Fast/Free vs Pro Gemini/Video routing
    let key = prefs.openrouter_key.trim().to_string();
    if key.is_empty() {
        return Err("Add your OpenRouter API key in Settings (or select a detected Local CLI subscription).".into());
    }
    let complex = is_complex_prompt(user_prompt, mode);
    let fast_model = if prefs.model.trim().is_empty() { ai::OPENROUTER_FREE_MODEL } else { prefs.model.trim() };
    let pro_model = if prefs.pro_model.trim().is_empty() { "google/gemini-2.5-pro" } else { prefs.pro_model.trim() };

    let (model, tier_label) = if !prefs.auto_route || complex {
        (pro_model.to_string(), format!("🧠 Pro Video · {pro_model}"))
    } else {
        (fast_model.to_string(), format!("⚡ Fast · {fast_model}"))
    };

    let image_data_url = if wants_visual_frame(user_prompt) { capture_playhead_frame_data_url(app) } else { None };
    let route_label = if image_data_url.is_some() { format!("{tier_label} + Vision") } else { tier_label };

    let req = ai::Request { provider: "openrouter".into(), key, model, server_url: String::new(), system, prompt: full_prompt, json: true, image_data_url };
    Ok((ai::spawn(ctx, req), route_label))
}

/// Invoke a detected local AI CLI subscription (`claude`, `gemini`, `agy`, `codex`) in headless mode.
pub fn spawn_cli_request(ctx: &egui::Context, cli: DetectedCli, prompt: String) -> Result<AiJob, String> {
    let job = AiJob::default();
    let slot = job.slot_arc();
    let ctx_clone = ctx.clone();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let cli_id = cli.id;
        let cli_label = cli.label;
        let run = move || {
            let res = std::panic::catch_unwind(|| run_local_cli_sync(&cli, &prompt)).unwrap_or_else(|_| Err(format!("{cli_label} failed unexpectedly")));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            ctx_clone.request_repaint();
        };
        if let Err(e) = std::thread::Builder::new().name(format!("ai-cli-{cli_id}")).spawn(run) {
            return Err(format!("Could not start {cli_label} worker: {e}"));
        }
        Ok(job)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (slot, ctx_clone, cli, prompt);
        Err("Local CLI subscriptions require the desktop app.".into())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_local_cli_sync(cli: &DetectedCli, prompt: &str) -> Result<String, String> {
    let args: Vec<&str> = match cli.id {
        "claude" => vec!["-p", prompt, "--output-format", "text"],
        "gemini" => vec!["-p", prompt],
        "codex" => vec!["exec", prompt],
        _ => vec!["-p", prompt], // agy / antigravity
    };
    let out = std::process::Command::new(&cli.binary).args(&args).output().map_err(|e| format!("Could not launch {} ({}): {e}", cli.label, cli.binary))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{} returned an error: {}", cli.label, err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return Err(format!("{} returned an empty response.", cli.label));
    }
    Ok(text)
}

/// Apply real NephClip audio repair tools (denoise, speech_enhance, highpass, dynamics, loudness
/// normalization) to selected or all audio clips in the active sequence.
pub fn apply_fix_audio(app: &mut FilmcraftApp, preset: &str, target_db: f64) -> Result<String, String> {
    let Some(seq) = app.session.active_sequence() else {
        return Err("Open a sequence with audio clips first.".into());
    };
    let selected_audio: Vec<u64> =
        seq.audio_tracks.iter().flat_map(|t| t.items.iter()).filter(|c| app.session.state.selection.contains(&c.id)).map(|c| c.id.0).collect();
    let targets: Vec<u64> =
        if !selected_audio.is_empty() { selected_audio } else { seq.audio_tracks.iter().flat_map(|t| t.items.iter()).map(|c| c.id.0).collect() };
    if targets.is_empty() {
        return Err("No audio clips found in the active sequence.".into());
    }

    let db = target_db.clamp(-24.0, 0.0);
    let effects: &[&str] = match preset {
        "denoise" => &["denoise", "highpass"],
        "warm_voice" => &["highpass", "vocal_enhancer", "dynamics_rack"],
        "music_duck" => &["parametric_eq"],
        "loudness" => &["dynamics_rack"],
        _ => &["denoise", "speech_enhance", "highpass", "dynamics_rack"], // voice_clean
    };

    let mut applied = 0usize;
    for cid in &targets {
        for fx in effects {
            if app.session.execute("effects.add", json!({"clip": cid, "effect": fx})).is_ok() {
                applied += 1;
            }
        }
    }
    if preset == "music_duck" {
        let _ = app.session.execute("clip.audioGain", json!({"clips": targets, "mode": "set", "db": -14.0}));
    } else {
        let _ = app.session.execute("clip.audioGain", json!({"clips": targets, "mode": "normalizeAll", "db": db}));
        let _ = app.session.execute("sequence.normalizeMixTrack", json!({"db": -1.0}));
    }
    Ok(format!("Applied audio repair ({preset}: {} effects on {} clip(s), normalized to {db:.1} dB).", applied, targets.len()))
}

/// Automatically ripple-cut silent gaps >= `min_gap_sec` using the active sequence's word-timed
/// transcript (working backwards so earlier timestamps remain exact).
pub fn apply_cut_silences(app: &mut FilmcraftApp, min_gap_sec: f64) -> Result<String, String> {
    let words = filmcraft_engine::transcript::sequence_words(&app.session);
    if words.len() < 2 {
        return Err("NEEDS_TRANSCRIPT".into());
    }
    let min_gap = Tick::from_seconds_f64(min_gap_sec.clamp(0.25, 10.0));
    let pad = Tick::from_seconds_f64(0.08);
    let mut gaps: Vec<(Tick, Tick)> = Vec::new();
    for pair in words.windows(2) {
        let gap_start = pair[0].end + pad;
        let gap_end = pair[1].start - pad;
        if gap_end > gap_start && (gap_end - gap_start) >= min_gap {
            gaps.push((gap_start, gap_end));
        }
    }
    if gaps.is_empty() {
        return Ok(format!("No silent gaps longer than {min_gap_sec:.2}s found."));
    }
    let mut removed = 0usize;
    for (g0, g1) in gaps.into_iter().rev() {
        let _ = app.session.execute("timeline.razor", json!({"time": g1.0}));
        let _ = app.session.execute("timeline.razor", json!({"time": g0.0}));
        let mid = Tick((g0.0 + g1.0) / 2);
        let to_del: Vec<u64> = app
            .session
            .active_sequence()
            .map(|q| q.all_tracks().flat_map(|t| t.items.iter()).filter(|c| c.start <= mid && c.end() >= mid).map(|c| c.id.0).collect())
            .unwrap_or_default();
        if !to_del.is_empty()
            && app.session.execute("timeline.select", json!({"clips": to_del})).is_ok()
            && app.session.execute("edit.clear", json!({"ripple": true})).is_ok()
        {
            removed += 1;
        }
    }
    Ok(format!("Auto-cut {removed} silent pause(s) (> {min_gap_sec:.2}s) with magnetic ripple."))
}

/// Generate an image via OpenRouter's image-capable models (e.g. `google/gemini-2.5-flash-image-preview`
/// or `black-forest-labs/flux-1.1-pro`) and save it to a temporary PNG file for auto-import.
pub fn spawn_image_generation(ctx: &egui::Context, prefs: &AiPrefs, prompt: String) -> Result<AiJob, String> {
    let key = prefs.openrouter_key.trim().to_string();
    if key.is_empty() {
        return Err("Add an OpenRouter API key in Settings to generate AI images.".into());
    }
    let model = if prefs.image_model.trim().is_empty() { "google/gemini-2.5-flash-image-preview".to_string() } else { prefs.image_model.trim().to_string() };
    let job = AiJob::default();
    let slot = job.slot_arc();
    let ctx_clone = ctx.clone();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let run = move || {
            let res = std::panic::catch_unwind(|| generate_image_via_openrouter(&key, &model, &prompt))
                .unwrap_or_else(|_| Err("AI image generation failed unexpectedly".into()));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            ctx_clone.request_repaint();
        };
        if let Err(e) = std::thread::Builder::new().name("ai-image-gen".into()).spawn(run) {
            return Err(format!("Could not start image generation thread: {e}"));
        }
        Ok(job)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (slot, ctx_clone, key, model, prompt);
        Err("AI image generation requires the desktop app.".into())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn generate_image_via_openrouter(key: &str, model: &str, prompt: &str) -> Result<String, String> {
    use std::io::Write;
    let body = json!({
        "model": model,
        "modalities": ["image", "text"],
        "messages": [{"role": "user", "content": prompt}],
    });
    let config = format!(
        "url = \"https://openrouter.ai/api/v1/chat/completions\"\nrequest = \"POST\"\nsilent\nshow-error\nmax-time = 180\nheader = \"Content-Type: application/json\"\nheader = {}\ndata-binary = {}\n",
        ai::quoted_curl(&format!("Authorization: Bearer {key}")),
        ai::quoted_curl(&body.to_string())
    );
    let mut child = std::process::Command::new("curl")
        .args(["--config", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run curl ({e})"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(config.as_bytes()).map_err(|e| format!("Could not send image request: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("Image request failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("OpenRouter network error: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let resp: Value = serde_json::from_slice(&out.stdout).map_err(|_| "OpenRouter returned non-JSON for image generation".to_string())?;
    if let Some(err) = resp.pointer("/error/message").and_then(Value::as_str) {
        return Err(format!("OpenRouter Image Error: {err}"));
    }

    let img_url = resp
        .pointer("/choices/0/message/images/0/image_url/url")
        .or_else(|| resp.pointer("/choices/0/message/images/0/url"))
        .or_else(|| resp.pointer("/data/0/url"))
        .and_then(Value::as_str);

    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dest = std::env::temp_dir().join(format!("nephclip_ai_img_{stamp}.png"));
    let dest_str = dest.to_string_lossy().to_string();

    if let Some(url) = img_url {
        if let Some(b64_part) = url.split("base64,").nth(1) {
            let decoded = base64_decode(b64_part).ok_or("Could not decode generated base64 image")?;
            std::fs::write(&dest, decoded).map_err(|e| format!("Could not write generated image: {e}"))?;
            return Ok(dest_str);
        }
        let dl = std::process::Command::new("curl").args(["-sL", "-o", &dest_str, url]).status();
        if dl.map(|s| s.success()).unwrap_or(false) && dest.exists() {
            return Ok(dest_str);
        }
    }
    Err(format!("Model {model} did not return an image. Pick an image-capable OpenRouter model (e.g. google/gemini-2.5-flash-image-preview)."))
}

/// Start an OpenRouter-backed audio transcription job for a media file path.
pub fn spawn_ai_transcription(ctx: &egui::Context, prefs: &AiPrefs, media_path: String, item_id: u64, create_captions: bool) -> Result<AiJob, String> {
    let key = prefs.openrouter_key.trim().to_string();
    if key.is_empty() {
        return Err("Add an OpenRouter API key in Settings ▸ AI Agent & OpenRouter to transcribe with AI.".into());
    }
    let model = if !prefs.pro_model.trim().is_empty() && prefs.pro_model.contains("gemini") {
        prefs.pro_model.trim().to_string()
    } else {
        "google/gemini-2.5-flash".to_string()
    };
    let job = AiJob::default();
    let slot = job.slot_arc();
    let ctx_clone = ctx.clone();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let run = move || {
            let res = std::panic::catch_unwind(|| transcribe_audio_via_openrouter(&key, &model, &media_path, item_id, create_captions))
                .unwrap_or_else(|_| Err("AI transcription failed unexpectedly".into()));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            ctx_clone.request_repaint();
        };
        if let Err(e) = std::thread::Builder::new().name("ai-transcribe".into()).spawn(run) {
            return Err(format!("Could not start transcription thread: {e}"));
        }
        Ok(job)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (slot, ctx_clone, key, model, media_path, item_id, create_captions);
        Err("AI transcription requires the desktop app.".into())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn transcribe_audio_via_openrouter(key: &str, model: &str, media_path: &str, item_id: u64, create_captions: bool) -> Result<String, String> {
    use std::io::Write;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let wav_path = std::env::temp_dir().join(format!("nephclip_tx_{stamp}.wav"));
    let wav_str = wav_path.to_string_lossy().to_string();

    let extracted = std::process::Command::new("ffmpeg")
        .args(["-y", "-i", media_path, "-t", "120", "-vn", "-ac", "1", "-ar", "16000", "-f", "wav", &wav_str])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        || std::process::Command::new("afconvert")
            .args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1", media_path, &wav_str])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

    if !extracted || !wav_path.exists() {
        return Err("Could not extract audio track (install ffmpeg or ensure the clip has audio).".into());
    }
    let bytes = std::fs::read(&wav_path).map_err(|e| format!("Could not read extracted audio: {e}"))?;
    let _ = std::fs::remove_file(&wav_path);
    if bytes.is_empty() {
        return Err("Extracted audio track is empty.".into());
    }
    let b64 = base64_encode(&bytes);

    let body = json!({
        "model": model,
        "messages": [
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "Transcribe this audio accurately with word-level timestamps in seconds. Return ONLY a valid JSON object: {\"language\":\"en\",\"words\":[{\"word\":\"Hello\",\"start\":0.0,\"end\":0.4}]}."
                    },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": b64,
                            "format": "wav"
                        }
                    }
                ]
            }
        ]
    });

    let config = format!(
        "url = \"https://openrouter.ai/api/v1/chat/completions\"\nrequest = \"POST\"\nsilent\nshow-error\nmax-time = 180\nheader = \"Content-Type: application/json\"\nheader = {}\ndata-binary = {}\n",
        ai::quoted_curl(&format!("Authorization: Bearer {key}")),
        ai::quoted_curl(&body.to_string())
    );
    let mut child = std::process::Command::new("curl")
        .args(["--config", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run curl ({e})"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(config.as_bytes()).map_err(|e| format!("Could not send audio request: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("Transcription request failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("OpenRouter network error: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let resp: Value = serde_json::from_slice(&out.stdout).map_err(|_| "OpenRouter returned non-JSON for transcription".to_string())?;
    let text = ai::read_answer("openrouter", &resp)?;
    Ok(json!({
        "itemId": item_id,
        "createCaptions": create_captions,
        "raw": text,
    })
    .to_string())
}

/// Apply the finished AI transcription JSON into NephClip via `transcript.set` (and optionally
/// `transcript.createCaptions`).
pub fn apply_ai_transcription(app: &mut FilmcraftApp, payload: &str) -> Result<String, String> {
    let env: Value = serde_json::from_str(payload).map_err(|e| format!("Invalid transcription payload: {e}"))?;
    let item_id = env.get("itemId").and_then(Value::as_u64).ok_or("Missing media itemId")?;
    let create_captions = env.get("createCaptions").and_then(Value::as_bool).unwrap_or(true);
    let raw = env.get("raw").and_then(Value::as_str).unwrap_or("");
    let start = raw.find('{').ok_or("Model did not return JSON transcript")?;
    let end = raw.rfind('}').ok_or("Model did not return complete JSON transcript")?;
    let parsed: Value = serde_json::from_str(raw.get(start..=end).unwrap_or("{}")).map_err(|e| format!("Could not parse transcript JSON: {e}"))?;
    let lang = parsed.get("language").and_then(Value::as_str).unwrap_or("en");
    let words = parsed.get("words").and_then(Value::as_array).ok_or("Transcript JSON missing `words` array")?;
    if words.is_empty() {
        return Err("No speech detected in the audio.".into());
    }
    let mut tick_words = Vec::with_capacity(words.len());
    for w in words {
        let text = w.get("text").or_else(|| w.get("word")).and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let s_sec = w.get("start").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
        let e_sec = w.get("end").and_then(Value::as_f64).unwrap_or(s_sec + 0.25).max(s_sec + 0.05);
        tick_words.push(json!({
            "text": text,
            "start": Tick::from_seconds_f64(s_sec).0,
            "end": Tick::from_seconds_f64(e_sec).0,
        }));
    }
    if tick_words.is_empty() {
        return Err("No speech words parsed from AI transcript.".into());
    }
    let count = tick_words.len();
    app.session
        .execute(
            "transcript.set",
            json!({
                "item": item_id,
                "transcript": {
                    "language": lang,
                    "source": "openrouter-ai",
                    "speakers": [{"name": "Speaker 1"}],
                    "words": tick_words,
                }
            }),
        )
        .map_err(|e| e.to_string())?;
    if create_captions {
        let _ = app.session.execute("transcript.createCaptions", json!({"maxChars": 42}));
    }
    Ok(format!("Transcribed {count} words and added to sequence{}.", if create_captions { " with captions" } else { "" }))
}

/// Spawn a background skill bridge runner for Remotion, Hyperframes, or Sculta 3D.
pub fn spawn_skill_bridge(ctx: &egui::Context, prefs: &AiPrefs, skill: &'static str, prompt: String, seconds: f64) -> AiJob {
    let root = skills_root(prefs);
    let job = AiJob::default();
    let slot = job.slot_arc();
    let ctx_clone = ctx.clone();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let run = move || {
            let res = std::panic::catch_unwind(|| run_skill_bridge_sync(root.as_deref(), skill, &prompt, seconds))
                .unwrap_or_else(|_| Err(format!("{skill} skill bridge failed unexpectedly")));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            ctx_clone.request_repaint();
        };
        if let Err(e) = std::thread::Builder::new().name(format!("skill-{skill}")).spawn(run) {
            *job.slot_arc().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(format!("Could not start {skill} worker: {e}")));
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (root, skill, prompt, seconds, slot, ctx_clone);
        *job.slot_arc().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err("Skill bridges require the desktop app.".into()));
    }
    job
}

#[cfg(not(target_arch = "wasm32"))]
fn run_skill_bridge_sync(skills_root: Option<&Path>, skill: &str, prompt: &str, seconds: f64) -> Result<String, String> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let out_dir = std::env::temp_dir().join(format!("nephclip_{skill}_{stamp}"));
    let _ = std::fs::create_dir_all(&out_dir);

    if skill == "sculta_3d"
        && let Some(root) = skills_root
    {
        let sculta_dir = root.join("sculta");
        if sculta_dir.join("package.json").exists() {
            let out_png = out_dir.join("sculta_render.png");
            let status = std::process::Command::new("npx")
                .current_dir(&sculta_dir)
                .args(["sculta", "render", "--prompt", prompt, "--out", &out_png.to_string_lossy()])
                .output();
            if let Ok(o) = status
                && o.status.success()
                && out_png.exists()
            {
                return Ok(json!({"kind": "media", "path": out_png.to_string_lossy(), "skill": skill, "prompt": prompt}).to_string());
            }
        }
    }

    Ok(json!({
        "kind": "native_plan",
        "skill": skill,
        "prompt": prompt,
        "seconds": seconds.clamp(2.0, 60.0),
    })
    .to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn base64_encode(input: &[u8]) -> String {
    const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(LUT[((n >> 18) & 63) as usize] as char);
        out.push(LUT[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { LUT[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { LUT[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let msg = b"NephClip AI Agent 2026!";
            let enc = base64_encode(msg);
            assert_eq!(base64_decode(&enc).as_deref(), Some(msg.as_slice()));
        }
    }

    #[test]
    fn complexity_router_distinguishes_simple_and_complex() {
        assert!(!is_complex_prompt("split at playhead", SkillMode::All));
        assert!(!is_complex_prompt("ripple delete", SkillMode::All));
        assert!(is_complex_prompt("fix the sound and remove background noise", SkillMode::All));
        assert!(is_complex_prompt("color grade this shot to look cinematic", SkillMode::All));
        assert!(is_complex_prompt("create an image of a sunset", SkillMode::All));
    }
}

/// Download the optional CoreML SAM 2 Small model package into `<data dir>/models/sam2/`.
/// Runs in a background thread so the UI stays responsive.
pub fn spawn_sam2_download(ctx: &egui::Context) -> AiJob {
    let job = AiJob::default();
    let slot = job.slot_arc();
    let ctx_clone = ctx.clone();
    #[cfg(not(target_arch = "wasm32"))]
    {
        let run = move || {
            let res = std::panic::catch_unwind(download_sam2_sync).unwrap_or_else(|_| Err("SAM 2 download failed unexpectedly".into()));
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            ctx_clone.request_repaint();
        };
        if let Err(e) = std::thread::Builder::new().name("sam2-download".into()).spawn(run) {
            *job.slot_arc().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(format!("Could not start SAM 2 download: {e}")));
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (&slot, &ctx_clone);
        *job.slot_arc().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err("CoreML SAM 2 download is only available on macOS.".into()));
    }
    job
}

#[cfg(not(target_arch = "wasm32"))]
fn download_sam2_sync() -> Result<String, String> {
    let dir = filmcraft_engine::masks::sam2_model_dir().ok_or_else(|| "Could not resolve NephClip data directory".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let zip_path = dir.join("SAM2SmallImageEncoderFLOAT16.mlpackage.zip");
    // Official Apple CoreML SAM 2 Small image encoder archive on Hugging Face (Apache-2.0).
    let url = "https://huggingface.co/apple/coreml-sam2-small/resolve/main/SAM2SmallImageEncoderFLOAT16.mlpackage.zip";
    let out = std::process::Command::new("curl")
        .args(["-fL", "--max-time", "600", "-o"])
        .arg(&zip_path)
        .arg(url)
        .output()
        .map_err(|e| format!("Could not run curl ({e})"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&zip_path);
        return Err(format!("CoreML SAM 2 download failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let unzip = std::process::Command::new("unzip")
        .args(["-oq"])
        .arg(&zip_path)
        .arg("-d")
        .arg(&dir)
        .output()
        .map_err(|e| format!("Could not extract SAM 2 package ({e})"))?;
    let _ = std::fs::remove_file(&zip_path);
    if !unzip.status.success() {
        return Err(format!("Could not unpack CoreML SAM 2: {}", String::from_utf8_lossy(&unzip.stderr).trim()));
    }
    let marker = json!({
        "model": "apple/coreml-sam2-small",
        "license": "Apache-2.0",
        "path": dir.display().to_string(),
    });
    let _ = std::fs::write(dir.join("sam2_installed.json"), marker.to_string());
    Ok(format!("CoreML SAM 2 Small installed to {}", dir.display()))
}

/// Remove the downloaded optional CoreML SAM 2 model directory to free disk space.
pub fn remove_sam2_models() -> Result<String, String> {
    let dir = filmcraft_engine::masks::sam2_model_dir().ok_or_else(|| "Could not resolve NephClip data directory".to_string())?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("Could not remove {}: {e}", dir.display()))?;
    }
    Ok("Removed CoreML SAM 2 local model files.".into())
}
