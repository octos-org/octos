//! Persistent local storage for cloned voice samples and generated H3 videos,
//! plus pure-Rust PCM WAV parsing/stitching and optional `ffmpeg` transcoding.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

static VOICE_INDEX_LOCK: Mutex<()> = Mutex::new(());
static VIDEO_INDEX_LOCK: Mutex<()> = Mutex::new(());
static PODCAST_INDEX_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredVoiceRecord {
    pub id: String,
    pub name: String,
    pub lang: String,
    pub builtin: bool,
    pub filename: String,
    #[serde(default)]
    pub ref_text: Option<String>,
    #[serde(default)]
    pub duration_sec: Option<f64>,
    #[serde(default)]
    pub created_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredVideoRecord {
    pub id: String,
    pub owner_user_id: String,
    pub title: String,
    pub prompt: String,
    pub handle: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub model: String,
    pub tier: String,
    pub out_res: String,
    pub work_res: String,
    pub frames: u32,
    pub clip_s: f64,
    pub total_s: f64,
    pub seed: u64,
    pub steps: u32,
    pub sr_mode: String,
    #[serde(default)]
    pub sr_backend: Option<String>,
    #[serde(default)]
    pub te_s: Option<f64>,
    #[serde(default)]
    pub dit_s: Option<f64>,
    #[serde(default)]
    pub vdec_s: Option<f64>,
    #[serde(default)]
    pub avae_s: Option<f64>,
    #[serde(default)]
    pub mux_s: Option<f64>,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPodcastTurn {
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPodcastRecord {
    pub id: String,
    pub owner_user_id: String,
    pub title: String,
    pub handle: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub duration_sec: f64,
    pub turn_count: usize,
    #[serde(default)]
    pub host_a_label: Option<String>,
    #[serde(default)]
    pub host_b_label: Option<String>,
    #[serde(default)]
    pub turns: Vec<StoredPodcastTurn>,
    pub created_at: u64,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn voices_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("voices")
}

fn videos_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("videos")
}

fn podcasts_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("podcasts")
}

fn read_json_vec<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<T>>(&raw).ok())
        .unwrap_or_default()
}

fn write_json_atomic<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", Uuid::now_v7().simple()));
    let body = serde_json::to_string_pretty(items)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cloned voice registry (`<data_dir>/voices/`)
// ---------------------------------------------------------------------------

pub fn list_stored_voices(data_dir: &Path) -> Vec<StoredVoiceRecord> {
    let _guard = VOICE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = voices_dir(data_dir);
    let mut items: Vec<StoredVoiceRecord> = read_json_vec(&dir.join("index.json"));
    items.retain(|v| dir.join(&v.filename).is_file());
    items.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    items
}

pub fn get_stored_voice(data_dir: &Path, id: &str) -> Option<(StoredVoiceRecord, Vec<u8>)> {
    let _guard = VOICE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = voices_dir(data_dir);
    let items: Vec<StoredVoiceRecord> = read_json_vec(&dir.join("index.json"));
    let rec = items.into_iter().find(|v| v.id == id)?;
    let audio = std::fs::read(dir.join(&rec.filename)).ok()?;
    Some((rec, audio))
}

pub fn register_stored_voice(
    data_dir: &Path,
    name: &str,
    lang: &str,
    ref_text: Option<&str>,
    wav_bytes: &[u8],
) -> Result<StoredVoiceRecord> {
    let _guard = VOICE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = voices_dir(data_dir);
    std::fs::create_dir_all(&dir)?;

    let short = Uuid::now_v7().simple().to_string();
    let id = format!("clone_{}", &short[..12]);
    let filename = format!("{id}.wav");
    std::fs::write(dir.join(&filename), wav_bytes)
        .with_context(|| format!("failed to write voice reference {filename}"))?;

    let duration_sec = wav_duration_sec(wav_bytes).map(|d| (d * 10.0).round() / 10.0);
    let record = StoredVoiceRecord {
        id,
        name: name.trim().to_string(),
        lang: lang.trim().to_string(),
        builtin: false,
        filename,
        ref_text: ref_text
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        duration_sec,
        created_at: Some(now_unix_secs()),
    };

    let index_path = dir.join("index.json");
    let mut items: Vec<StoredVoiceRecord> = read_json_vec(&index_path);
    items.retain(|v| v.id != record.id);
    items.insert(0, record.clone());
    write_json_atomic(&index_path, &items)?;
    Ok(record)
}

pub fn delete_stored_voice(data_dir: &Path, id: &str) -> Result<bool> {
    let _guard = VOICE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = voices_dir(data_dir);
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredVoiceRecord> = read_json_vec(&index_path);
    let before = items.len();
    let mut removed_file = None;
    items.retain(|v| {
        if v.id == id {
            removed_file = Some(v.filename.clone());
            false
        } else {
            true
        }
    });
    if items.len() == before {
        return Ok(false);
    }
    if let Some(fname) = removed_file {
        let _ = std::fs::remove_file(dir.join(fname));
    }
    write_json_atomic(&index_path, &items)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Generated video gallery (`<data_dir>/videos/`)
// ---------------------------------------------------------------------------

pub fn list_stored_videos(
    data_dir: &Path,
    owner_user_id: &str,
    is_admin: bool,
) -> Vec<StoredVideoRecord> {
    let _guard = VIDEO_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items: Vec<StoredVideoRecord> = read_json_vec(&videos_dir(data_dir).join("index.json"));
    if !is_admin {
        items.retain(|v| v.owner_user_id == owner_user_id);
    }
    items.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    items
}

pub fn record_stored_video(
    data_dir: &Path,
    record: StoredVideoRecord,
) -> Result<StoredVideoRecord> {
    let _guard = VIDEO_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = videos_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredVideoRecord> = read_json_vec(&index_path);
    items.retain(|v| v.id != record.id);
    items.insert(0, record.clone());
    items.truncate(100);
    write_json_atomic(&index_path, &items)?;
    Ok(record)
}

pub fn delete_stored_video(
    data_dir: &Path,
    id: &str,
    owner_user_id: &str,
    is_admin: bool,
) -> Result<bool> {
    let _guard = VIDEO_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = videos_dir(data_dir);
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredVideoRecord> = read_json_vec(&index_path);
    let before = items.len();
    items.retain(|v| !(v.id == id && (is_admin || v.owner_user_id == owner_user_id)));
    if items.len() == before {
        return Ok(false);
    }
    write_json_atomic(&index_path, &items)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Generated podcast library (`<data_dir>/podcasts/`)
// ---------------------------------------------------------------------------

pub fn list_stored_podcasts(
    data_dir: &Path,
    owner_user_id: &str,
    is_admin: bool,
) -> Vec<StoredPodcastRecord> {
    let _guard = PODCAST_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items: Vec<StoredPodcastRecord> =
        read_json_vec(&podcasts_dir(data_dir).join("index.json"));
    if !is_admin {
        items.retain(|p| p.owner_user_id == owner_user_id);
    }
    items.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    items
}

pub fn record_stored_podcast(
    data_dir: &Path,
    record: StoredPodcastRecord,
) -> Result<StoredPodcastRecord> {
    let _guard = PODCAST_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = podcasts_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredPodcastRecord> = read_json_vec(&index_path);
    items.retain(|p| p.id != record.id);
    items.insert(0, record.clone());
    items.truncate(100);
    write_json_atomic(&index_path, &items)?;
    Ok(record)
}

pub fn rename_stored_podcast(
    data_dir: &Path,
    id: &str,
    title: &str,
    owner_user_id: &str,
    is_admin: bool,
) -> Result<Option<StoredPodcastRecord>> {
    let _guard = PODCAST_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = podcasts_dir(data_dir);
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredPodcastRecord> = read_json_vec(&index_path);
    let mut updated = None;
    for item in &mut items {
        if item.id == id && (is_admin || item.owner_user_id == owner_user_id) {
            item.title = title.to_string();
            updated = Some(item.clone());
            break;
        }
    }
    if updated.is_some() {
        write_json_atomic(&index_path, &items)?;
    }
    Ok(updated)
}

pub fn delete_stored_podcast(
    data_dir: &Path,
    id: &str,
    owner_user_id: &str,
    is_admin: bool,
) -> Result<bool> {
    let _guard = PODCAST_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = podcasts_dir(data_dir);
    let index_path = dir.join("index.json");
    let mut items: Vec<StoredPodcastRecord> = read_json_vec(&index_path);
    let before = items.len();
    items.retain(|p| !(p.id == id && (is_admin || p.owner_user_id == owner_user_id)));
    if items.len() == before {
        return Ok(false);
    }
    write_json_atomic(&index_path, &items)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Pure-Rust PCM WAV parsing, stitching, and optional `ffmpeg` transcoding
// ---------------------------------------------------------------------------

pub struct ParsedWav<'a> {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub pcm_data: &'a [u8],
}

pub fn parse_wav(bytes: &[u8]) -> Result<ParsedWav<'_>> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("input is not a valid RIFF WAVE file");
    }
    let mut offset = 12usize;
    let mut sample_rate = None;
    let mut channels = None;
    let mut bits_per_sample = None;
    let mut pcm_data = None;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;
        let end = offset.saturating_add(chunk_len).min(bytes.len());
        if chunk_id == b"fmt " && end - offset >= 16 {
            let audio_fmt = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            if audio_fmt != 1 {
                bail!("unsupported WAV format tag {audio_fmt} (only PCM supported)");
            }
            channels = Some(u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]));
            sample_rate = Some(u32::from_le_bytes([
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ]));
            bits_per_sample = Some(u16::from_le_bytes([bytes[offset + 14], bytes[offset + 15]]));
        } else if chunk_id == b"data" {
            pcm_data = Some(&bytes[offset..end]);
        }
        offset = end + (chunk_len & 1);
    }

    let sample_rate = sample_rate.ok_or_else(|| eyre::eyre!("WAV missing fmt chunk"))?;
    let channels = channels.ok_or_else(|| eyre::eyre!("WAV missing channels"))?;
    let bits_per_sample = bits_per_sample.ok_or_else(|| eyre::eyre!("WAV missing bits"))?;
    let pcm_data = pcm_data.ok_or_else(|| eyre::eyre!("WAV missing data chunk"))?;
    if sample_rate == 0 || channels == 0 || bits_per_sample == 0 {
        bail!("invalid WAV format parameters");
    }
    Ok(ParsedWav {
        sample_rate,
        channels,
        bits_per_sample,
        pcm_data,
    })
}

pub fn wav_duration_sec(bytes: &[u8]) -> Option<f64> {
    let parsed = parse_wav(bytes).ok()?;
    let bytes_per_sec = f64::from(parsed.sample_rate)
        * f64::from(parsed.channels)
        * f64::from(parsed.bits_per_sample / 8);
    if bytes_per_sec <= 0.0 {
        return None;
    }
    Some(parsed.pcm_data.len() as f64 / bytes_per_sec)
}

pub fn encode_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let riff_len = 36u32.saturating_add(data_len);

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Concatenate PCM WAV turns with `pause_ms` silence inserted between turns.
pub fn stitch_wav_segments(segments: &[Vec<u8>], pause_ms: u32) -> Result<(Vec<u8>, f64)> {
    if segments.is_empty() {
        bail!("no audio segments to stitch");
    }
    let first = parse_wav(&segments[0])?;
    let sr = first.sample_rate;
    let ch = first.channels;
    let bps = first.bits_per_sample;
    let frame_bytes = usize::from(ch) * usize::from(bps / 8);
    let pause_frames = (u64::from(sr) * u64::from(pause_ms) / 1000) as usize;
    let silence = vec![0u8; pause_frames * frame_bytes];

    let total_pcm_est: usize = segments.iter().map(Vec::len).sum::<usize>()
        + silence.len() * segments.len().saturating_sub(1);
    let mut combined = Vec::with_capacity(total_pcm_est);

    for (idx, seg) in segments.iter().enumerate() {
        let parsed = parse_wav(seg)?;
        if parsed.sample_rate != sr || parsed.channels != ch || parsed.bits_per_sample != bps {
            bail!(
                "mismatched WAV format in segment {idx}: expected {sr}Hz/{ch}ch/{bps}bit, got {}Hz/{}ch/{}bit",
                parsed.sample_rate,
                parsed.channels,
                parsed.bits_per_sample
            );
        }
        if idx > 0 && !silence.is_empty() {
            combined.extend_from_slice(&silence);
        }
        combined.extend_from_slice(parsed.pcm_data);
    }

    let bytes_per_sec = f64::from(sr) * frame_bytes as f64;
    let duration_sec = combined.len() as f64 / bytes_per_sec;
    Ok((encode_wav(&combined, sr, ch, bps), duration_sec))
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("OCTOS_FFMPEG_BIN")
        && Path::new(&path).is_file()
    {
        return Some(PathBuf::from(path));
    }
    if let Ok(home) = std::env::var("HOME") {
        let local = PathBuf::from(home).join(".local/bin/ffmpeg");
        if local.is_file() {
            return Some(local);
        }
    }
    for candidate in [
        "/opt/homebrew/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/usr/bin/ffmpeg",
    ] {
        if Path::new(candidate).is_file() {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

/// Normalize non-WAV audio uploads (e.g., browser `.webm`/`.mp3`/`.m4a`) to 24 kHz mono PCM WAV.
pub async fn normalize_audio_to_wav(bytes: &[u8]) -> Result<Vec<u8>> {
    if parse_wav(bytes).is_ok() {
        return Ok(bytes.to_vec());
    }
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("non-WAV audio upload requires ffmpeg in PATH to convert to WAV");
    };
    let tmp_dir = std::env::temp_dir().join(format!("octos-audio-{}", Uuid::now_v7().simple()));
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let in_path = tmp_dir.join("input.bin");
    let out_path = tmp_dir.join("output.wav");
    tokio::fs::write(&in_path, bytes).await?;

    let status = tokio::process::Command::new(ffmpeg)
        .args(["-y", "-v", "error", "-i"])
        .arg(&in_path)
        .args(["-ac", "1", "-ar", "24000", "-sample_fmt", "s16"])
        .arg(&out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await;

    let result = match status {
        Ok(out) if out.status.success() => tokio::fs::read(&out_path)
            .await
            .context("failed to read normalized WAV"),
        Ok(out) => Err(eyre::eyre!(
            "ffmpeg audio conversion failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(eyre::eyre!("failed to invoke ffmpeg: {e}")),
    };
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    result
}

/// Transcode a WAV buffer to MP3 using `ffmpeg`, returning `None` if `ffmpeg` is unavailable.
pub async fn transcode_wav_to_mp3(wav_bytes: &[u8]) -> Option<Vec<u8>> {
    let ffmpeg = find_ffmpeg()?;
    let tmp_dir = std::env::temp_dir().join(format!("octos-mp3-{}", Uuid::now_v7().simple()));
    tokio::fs::create_dir_all(&tmp_dir).await.ok()?;
    let in_path = tmp_dir.join("podcast.wav");
    let out_path = tmp_dir.join("podcast.mp3");
    tokio::fs::write(&in_path, wav_bytes).await.ok()?;

    let out = tokio::process::Command::new(ffmpeg)
        .args(["-y", "-v", "error", "-i"])
        .arg(&in_path)
        .args(["-codec:a", "libmp3lame", "-b:a", "192k"])
        .arg(&out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .ok();

    let mp3 = if out.is_some_and(|s| s.success()) {
        tokio::fs::read(&out_path).await.ok()
    } else {
        None
    };
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    mp3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stitch_wav_inserts_exact_silence_and_computes_duration() {
        let seg_a = encode_wav(&vec![1u8; 48_000], 24_000, 1, 16); // 1.0s
        let seg_b = encode_wav(&vec![2u8; 24_000], 24_000, 1, 16); // 0.5s
        let (stitched, dur) = stitch_wav_segments(&[seg_a, seg_b], 500).unwrap();
        assert!((dur - 2.0).abs() < 0.001, "expected 2.0s, got {dur}");
        let parsed = parse_wav(&stitched).unwrap();
        assert_eq!(parsed.sample_rate, 24_000);
        assert_eq!(parsed.channels, 1);
        assert_eq!(parsed.pcm_data.len(), 48_000 + 24_000 + 24_000);
    }

    #[test]
    fn voice_and_video_stores_persist_and_delete_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let wav = encode_wav(&vec![0u8; 96_000], 24_000, 1, 16); // 2.0s
        let voice = register_stored_voice(dir.path(), "Dou Wentao", "Chinese", None, &wav).unwrap();
        assert_eq!(voice.duration_sec, Some(2.0));
        assert_eq!(list_stored_voices(dir.path()).len(), 1);
        let (_, loaded) = get_stored_voice(dir.path(), &voice.id).unwrap();
        assert_eq!(loaded, wav);
        assert!(delete_stored_voice(dir.path(), &voice.id).unwrap());
        assert!(list_stored_voices(dir.path()).is_empty());

        let video = StoredVideoRecord {
            id: "vid_123".into(),
            owner_user_id: "local".into(),
            title: "Ocean sunset".into(),
            prompt: "Ocean waves at sunset".into(),
            handle: "up/abc/ocean.mp4".into(),
            filename: "ocean.mp4".into(),
            mime_type: "video/mp4".into(),
            size_bytes: 1024,
            model: "minimax-h3".into(),
            tier: "realtime_hd".into(),
            out_res: "768x448".into(),
            work_res: "768x448".into(),
            frames: 124,
            clip_s: 5.16,
            total_s: 16.3,
            seed: 42,
            steps: 2,
            sr_mode: "ane".into(),
            sr_backend: Some("ane_span2x".into()),
            te_s: Some(0.67),
            dit_s: Some(12.56),
            vdec_s: Some(2.34),
            avae_s: Some(0.45),
            mux_s: Some(0.26),
            created_at: 100,
        };
        record_stored_video(dir.path(), video).unwrap();
        assert_eq!(list_stored_videos(dir.path(), "local", false).len(), 1);
        assert!(list_stored_videos(dir.path(), "other", false).is_empty());
        assert!(delete_stored_video(dir.path(), "vid_123", "local", false).unwrap());
        assert!(list_stored_videos(dir.path(), "local", false).is_empty());

        let podcast = StoredPodcastRecord {
            id: "pod_123".into(),
            owner_user_id: "local".into(),
            title: "Raw **Title**".into(),
            handle: "up/abc/pod.mp3".into(),
            filename: "pod.mp3".into(),
            mime_type: "audio/mpeg".into(),
            size_bytes: 2048,
            duration_sec: 12.5,
            turn_count: 2,
            host_a_label: Some("杨幂".into()),
            host_b_label: Some("窦文涛".into()),
            turns: vec![],
            created_at: 200,
        };
        record_stored_podcast(dir.path(), podcast).unwrap();
        let renamed = rename_stored_podcast(dir.path(), "pod_123", "Clean Title", "local", false)
            .unwrap()
            .unwrap();
        assert_eq!(renamed.title, "Clean Title");
        assert!(
            rename_stored_podcast(dir.path(), "pod_123", "Nope", "other", false)
                .unwrap()
                .is_none()
        );
        assert!(delete_stored_podcast(dir.path(), "pod_123", "local", false).unwrap());
    }
}
