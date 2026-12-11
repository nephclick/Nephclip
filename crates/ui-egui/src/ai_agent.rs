//! Integrated autonomous AI Video Agent for NephClip.
//!
//! Unlike a plain chatbot, this agent inspects the live project/sequence state, loads context from
//! locally installed agent skills (Remotion, Sculta 3D, Hyperframes, GSAP), and executes real
//! multi-step tool actions directly on `Session` (`timeline.*`, `edit.*`, `effects.*`,
//! `transitions.*`, `graphics.*`, `keyframes.*`, `transcript.*`, `file.exportMedia`) plus
//! OpenRouter audio transcription and external skill bridges (Remotion, Hyperframes, Sculta).

use std::path::{Path, PathBuf};

use filmcraft_engine::settings::AiPrefs;
use filmcraft_project::{ItemKind, MediaRef, TrackKind};
use filmcraft_time::TICKS_PER_SECOND;
use serde_json::{Value, json};

use crate::FilmcraftApp;
use crate::ai::{self, AiJob};

/// Popular OpenRouter models offered as one-click presets (the user can also enter any model ID).
pub const OPENROUTER_MODELS: &[(&str, &str)] = &[
    ("openrouter/free", "Free Auto"),
    ("google/gemini-2.5-flash", "Gemini 2.5 Flash"),
    ("anthropic/claude-sonnet-4", "Claude Sonnet 4"),
    ("openai/gpt-4o", "GPT-4o"),
    ("deepseek/deepseek-chat-v3-0324:free", "DeepSeek V3 (Free)"),
];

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

    pub fn key(self) -> &'static str {
        match self {
            SkillMode::All => "all",
            SkillMode::Remotion => "remotion",
            SkillMode::Hyperframes => "hyperframes",
            SkillMode::Gsap => "gsap",
            SkillMode::Sculta3d => "sculta",
            SkillMode::Transcribe => "transcribe",
        }
    }
}

/// One entry in the agent's live execution feed.
#[derive(Clone, Debug)]
pub struct AgentLogEntry {
    pub role: &'static str, // "user" | "agent" | "tool" | "error"
    pub text: String,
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

/// Read a short excerpt of a skill's `SKILL.md` so the AI agent follows its conventions.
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
        r#"You are NephClip's integrated autonomous AI Video Editing & Creation Agent (powered by OpenRouter and equipped with Remotion, Hyperframes, GSAP, and Sculta 3D skills).
You are NOT a passive chatbot: you directly control NephClip's timeline, effects, transitions, graphics, keyframes, transcription, and external skill pipelines.

Return ONLY a single valid JSON object (no markdown fences) with this exact schema:
{{
  "reply": "Short, clear summary of what you did",
  "steps": [
    // Zero or more tool actions executed in order:
    {{"tool": "command", "id": "<engine_command_id>", "params": {{...}}}},
    {{"tool": "animate", "style": "slide"|"zoom"|"fade"|"bounce"|"ken_burns"|"slide_left"|"slide_right", "clipId": 123}},
    {{"tool": "transition", "effect": "cross_dissolve"|"dip_to_black"|"dip_to_white"|"wipe"|"slide"|"push", "seconds": 0.6}},
    {{"tool": "add_title", "style": "title"|"lower_third"|"caption", "text": "Line 1\nLine 2"}},
    {{"tool": "transcribe", "createCaptions": true}},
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
- `"effects.add"` `{{"clip": <clipId>, "effect": "lumetri"|"gaussian_blur"|"sharpen"|"vignette"|"tint"|"black_white"|"brightness_contrast"|"transform"}}`
- `"effects.setParam"` `{{"clip": <clipId>, "effect": <index>, "param": "<name>", "value": <val>}}`
- `"graphics.newText"` `{{"text": "...", "newClip": true, "seconds": 4.0, "size": 72.0, "position": [960.0, 540.0]}}`
- `"graphics.template.apply"` `{{"template": "builtin:title-centered"|"builtin:lower-third-slab", "values": {{...}}}}`
- `"markers.add"` `{{"name": "...", "comment": "..."}}`
- `"transcript.createCaptions"` `{{"maxChars": 42}}` — generate captions from transcript
- `"transcript.deleteWords"` `{{"from": <idx>, "to": <idx>}}` — ripple-cut words from timeline
- `"media.createProxies"` `{{"items": [<mediaId>], "preset": "prores_proxy_quarter"}}`
- `"sequence.new"` `{{"name": "...", "width": 1920, "height": 1080, "fps": 30.0}}`

Always prefer concrete, executable `steps` over generic advice. Use the exact clip IDs, item IDs, and timestamps from the workspace JSON.{skill_notes}"#
    )
}

/// Start an OpenRouter-backed audio transcription job for a media file path.
/// Extracts mono 16kHz audio using `ffmpeg` or macOS `afconvert`, sends it to an audio-capable
/// OpenRouter model (e.g. `google/gemini-2.5-flash`), and returns a JSON array of `{"word","start","end"}`.
pub fn spawn_ai_transcription(ctx: &egui::Context, prefs: &AiPrefs, media_path: String, item_id: u64, create_captions: bool) -> Result<AiJob, String> {
    let key =
        if !prefs.openrouter_key.trim().is_empty() { prefs.openrouter_key.trim().to_string() } else { ai::key_of(prefs, &prefs.provider).trim().to_string() };
    if key.is_empty() {
        return Err("Add an OpenRouter API key in Settings ▸ AI Agent & OpenRouter to transcribe with AI.".into());
    }
    let model = if !prefs.model.trim().is_empty() && (prefs.model.contains("gemini") || prefs.model.contains("audio")) {
        prefs.model.trim().to_string()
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

    // Extract lightweight mono 16kHz WAV (first 120s max so payload stays well within API limits).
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
            "start": filmcraft_time::Tick::from_seconds_f64(s_sec).0,
            "end": filmcraft_time::Tick::from_seconds_f64(e_sec).0,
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
/// If a local render CLI is available in the skill repo, it renders to a temporary `.mp4`/`.png`;
/// otherwise it falls back cleanly to NephClip's native motion-graphics / timeline builder.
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

    // Check if Sculta CLI is available when running sculta_3d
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

    // Native NephClip fallback plan so Remotion, Hyperframes, and Sculta prompts ALWAYS produce
    // an editable multi-layer animated clip/sequence directly on the timeline!
    Ok(json!({
        "kind": "native_plan",
        "skill": skill,
        "prompt": prompt,
        "seconds": seconds.clamp(2.0, 60.0),
    })
    .to_string())
}

/// Simple standard-library base64 encoder (zero extra crate dependencies).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            assert_eq!(base64_encode(b""), "");
            assert_eq!(base64_encode(b"f"), "Zg==");
            assert_eq!(base64_encode(b"fo"), "Zm8=");
            assert_eq!(base64_encode(b"foo"), "Zm9v");
            assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        }
    }

    #[test]
    fn workspace_context_serializes_without_sequence() {
        let app = FilmcraftApp::new(filmcraft_engine::Session::default());
        let ctx = workspace_context(&app);
        assert!(ctx.get("media").is_some());
        assert!(ctx.get("installedSkills").is_some());
    }
}
