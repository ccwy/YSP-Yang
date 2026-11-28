use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use axum::http::{HeaderMap, Uri};
use bytes::Bytes;
use reqwest::Client;
use serde::Serialize;
use sha1::{Digest, Sha1};
use tokio::sync::Mutex;
use tracing::{info, warn};
use url::Url;

use crate::{
    cmg::CmgRuntime,
    config::Channel,
    constants::{
        ACTIVE_URL, MEDIA_HISTORY_MAX_SEGMENTS, MEDIA_LIVE_EDGE_HOLDBACK_SEGMENTS,
        MEDIA_PLAYLIST_WINDOW_SEGMENTS, MEDIA_PROCESSED_MAX_SEGMENTS, RUNTIME_IDLE_TTL_MS,
        USER_AGENT,
    },
    live::LiveClient,
    prefix::{abs_url, append_recursive_prefix},
    ts_decrypt::{decrypt_ts_segment, TsDecryptStats},
    ts_remux::{CmgVideoState, TsMuxState},
};

#[derive(Clone)]
pub struct MediaPipeline {
    live: LiveClient,
    http: Client,
    state: Arc<Mutex<MediaState>>,
}

#[derive(Default)]
struct MediaState {
    segments: HashMap<String, SegmentRef>,
    history: HashMap<String, Vec<SegmentRef>>,
    runtimes: HashMap<String, Arc<Mutex<ChannelRuntime>>>,
}

#[derive(Debug, Clone)]
struct SegmentRef {
    id: String,
    ch: String,
    livepid: String,
    url: String,
    duration: f64,
    sequence: i64,
}

struct ChannelRuntime {
    media_tag_id: String,
    page_url: String,
    cmg: CmgRuntime,
    video_state: CmgVideoState,
    mux_state: TsMuxState,
    processed: HashMap<i64, ProcessedSegment>,
    last_processed_sequence: Option<i64>,
    reset_count: u64,
    last_used_ms: u128,
}

#[derive(Clone)]
struct ProcessedSegment {
    bytes: Bytes,
    stats: TsDecryptStats,
}

#[derive(Serialize)]
struct SegmentDumpMeta<'a> {
    ch: &'a str,
    livepid: &'a str,
    sequence: i64,
    id: &'a str,
    url: &'a str,
    media_tag_id: &'a str,
    vmp_tag: &'a str,
    reset_count: u64,
    input_bytes: usize,
    output_bytes: usize,
    stats: TsDecryptStats,
}

#[derive(Debug)]
struct MediaPlaylist {
    url: String,
    media_sequence: i64,
    segments: Vec<ParsedSegment>,
}

#[derive(Debug, Clone)]
struct ParsedSegment {
    url: String,
    duration: f64,
    sequence: i64,
}

#[derive(Debug)]
struct ParsedM3u8 {
    media_sequence: i64,
    segments: Vec<ParsedSegment>,
    playlists: Vec<String>,
}

impl MediaPipeline {
    pub fn new(live: LiveClient) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self {
            live,
            http,
            state: Arc::new(Mutex::new(MediaState::default())),
        })
    }

    pub async fn local_ts_playlist(
        &self,
        channel: &Channel,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> Result<String> {
        let source = self.live.fetch_source(channel.clone()).await?;
        let history = match self.fetch_media_playlist(&source.url).await {
            Ok(playlist) => self.update_history(channel, &playlist).await,
            Err(first_error) => {
                self.live.invalidate_source(&source.cache_key).await;
                let cached_history = self.cached_history(&channel.livepid).await;
                if !cached_history.is_empty() {
                    self.live.refresh_source_background(channel.clone()).await;
                    warn!(
                        ch = %channel.ch,
                        livepid = %channel.livepid,
                        error = %error_chain(&first_error),
                        "serving cached media history while live source refreshes"
                    );
                    cached_history
                } else {
                    let refreshed = self.live.refresh_source_now(channel.clone()).await?;
                    let playlist = self
                        .fetch_media_playlist(&refreshed.url)
                        .await
                        .with_context(|| {
                            format!(
                                "refresh playback source after upstream m3u8 error: {}",
                                error_chain(&first_error)
                            )
                        })?;
                    self.update_history(channel, &playlist).await
                }
            }
        };
        let live_segments = playable_segment_window(&history);
        if live_segments.is_empty() {
            return Err(anyhow!("no playable upstream TS segments available"));
        }
        let target_duration = live_segments
            .iter()
            .map(|segment| segment.duration.max(1.0).ceil() as u64)
            .max()
            .unwrap_or(5)
            .max(1);
        let mut lines = vec![
            "#EXTM3U".to_string(),
            "#EXT-X-VERSION:3".to_string(),
            "#EXT-X-ALLOW-CACHE:NO".to_string(),
            "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
            format!("#EXT-X-TARGETDURATION:{target_duration}"),
            format!("#EXT-X-MEDIA-SEQUENCE:{}", live_segments[0].sequence),
        ];
        let total_duration: f64 = live_segments.iter().map(|s| s.duration.max(0.0)).sum();
        let now_wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as i64;
        let mut pdt_cursor_ms = now_wall_ms - (total_duration * 1000.0) as i64;
        {
            let mut state = self.state.lock().await;
            for segment in &live_segments {
                state.segments.insert(segment.id.clone(), segment.clone());
                lines.push(format!(
                    "#EXT-X-PROGRAM-DATE-TIME:{}",
                    rfc3339_ms(pdt_cursor_ms)
                ));
                pdt_cursor_ms += (segment.duration.max(0.0) * 1000.0) as i64;
                lines.push(format!("#EXTINF:{:.3},", segment.duration));
                let url = abs_url(
                    headers,
                    uri,
                    &format!("/segment/{}/{}.ts", channel.ch, segment.id),
                );
                lines.push(append_recursive_prefix(uri, &url));
            }
            trim_map(&mut state.segments, 512, |_, segment| segment.sequence);
            evict_idle_runtimes(&mut state);
        }
        Ok(format!("{}\n", lines.join("\n")))
    }

    pub async fn segment(&self, channel: &Channel, id: &str) -> Result<Bytes> {
        let segment = {
            let state = self.state.lock().await;
            state.segments.get(id).cloned()
        }
        .ok_or_else(|| anyhow!("unknown segment; refresh playlist first"))?;
        if segment.ch != channel.ch || segment.livepid != channel.livepid {
            return Err(anyhow!("segment does not belong to channel"));
        }
        let runtime = self.runtime_for_channel(&segment.livepid).await?;
        runtime.lock().await.last_used_ms = now_ms();
        let bytes = self.process_segment(runtime, segment).await?;
        Ok(bytes)
    }

    async fn runtime_for_channel(&self, livepid: &str) -> Result<Arc<Mutex<ChannelRuntime>>> {
        if let Some(existing) = self.state.lock().await.runtimes.get(livepid).cloned() {
            return Ok(existing);
        }
        let media_tag_id = new_media_tag_id();
        let page_url = format!("{ACTIVE_URL}/tv/home?pid={livepid}");
        let mut cmg = CmgRuntime::load_for_page(&page_url)
            .with_context(|| format!("load CMG runtime for channel {livepid}"))?;
        cmg.prime(&media_tag_id)
            .with_context(|| format!("prime CMG runtime for channel {livepid}"))?;
        let runtime = Arc::new(Mutex::new(ChannelRuntime {
            media_tag_id,
            page_url,
            cmg,
            video_state: CmgVideoState::default(),
            mux_state: TsMuxState::default(),
            processed: HashMap::new(),
            last_processed_sequence: None,
            reset_count: 0,
            last_used_ms: now_ms(),
        }));
        let mut state = self.state.lock().await;
        Ok(state
            .runtimes
            .entry(livepid.to_string())
            .or_insert_with(|| runtime.clone())
            .clone())
    }

    async fn process_segment(
        &self,
        runtime: Arc<Mutex<ChannelRuntime>>,
        segment: SegmentRef,
    ) -> Result<Bytes> {
        let mut runtime = runtime.lock().await;
        let sequence = segment.sequence;
        if let Some(cached) = runtime.processed.get(&sequence) {
            return Ok(cached.bytes.clone());
        }

        match runtime.last_processed_sequence {
            None => {
                for predecessor in self
                    .contiguous_predecessors(&segment.livepid, sequence)
                    .await
                {
                    if runtime.processed.contains_key(&predecessor.sequence) {
                        continue;
                    }
                    self.process_segment_payload_locked(&mut runtime, predecessor)
                        .await?;
                }
            }
            Some(last) if sequence < last => {
                return Err(anyhow!(
                    "segment {sequence} is older than runtime sequence {last} and was not cached"
                ));
            }
            Some(last) if sequence > last + 1 => {
                let missing = self
                    .missing_predecessors(&segment.livepid, last + 1, sequence)
                    .await;
                if missing.len() != (sequence - last - 1) as usize {
                    reset_runtime_locked(&mut runtime).with_context(|| {
                        format!("reset CMG runtime after sequence gap {last}->{sequence}")
                    })?;
                    for predecessor in self
                        .contiguous_predecessors(&segment.livepid, sequence)
                        .await
                    {
                        self.process_segment_payload_locked(&mut runtime, predecessor)
                            .await?;
                    }
                } else {
                    for predecessor in missing {
                        self.process_segment_payload_locked(&mut runtime, predecessor)
                            .await?;
                    }
                }
            }
            _ => {}
        }

        let processed = self
            .process_segment_payload_locked(&mut runtime, segment)
            .await?;
        Ok(processed.bytes)
    }

    async fn process_segment_payload_locked(
        &self,
        runtime: &mut ChannelRuntime,
        segment: SegmentRef,
    ) -> Result<ProcessedSegment> {
        if let Some(cached) = runtime.processed.get(&segment.sequence) {
            return Ok(cached.clone());
        }
        let response = self
            .http
            .get(&segment.url)
            .header("referer", format!("{ACTIVE_URL}/"))
            .header("user-agent", USER_AGENT)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let bytes = response.bytes().await?;
            return Err(anyhow!(
                "upstream segment failed status={}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&bytes[..bytes.len().min(300)])
            ));
        }
        let input = response.bytes().await?;
        let (decrypted, stats) =
            decrypt_ts_segment(
                &mut runtime.cmg,
                &mut runtime.video_state,
                &runtime.media_tag_id,
                ACTIVE_URL,
                &input,
            )
                .with_context(|| {
                    format!(
                        "decrypt TS segment sequence={} url={}",
                        segment.sequence, segment.url
                    )
                })?;
        // 全量转封装：把（已解密正确的）原始 TS 交给 ffmpeg 重新封装成标准新 TS。
        // 产物与上游字节不同(抗风控)，且 iOS/盒子/浏览器都认(成熟 muxer)；
        // -copyts 保留原始 PTS/DTS 时间线，-c copy 只转封装不转码(CPU 很低)。
        let output = ffmpeg_remux(&decrypted)
            .await
            .with_context(|| format!("ffmpeg remux segment seq={}", segment.sequence))?;
        dump_segment_if_enabled(
            SegmentDumpMeta {
                ch: &segment.ch,
                livepid: &segment.livepid,
                sequence: segment.sequence,
                id: &segment.id,
                url: &segment.url,
                media_tag_id: &runtime.media_tag_id,
                vmp_tag: runtime.cmg.vmp_tag(),
                reset_count: runtime.reset_count,
                input_bytes: input.len(),
                output_bytes: output.len(),
                stats,
            },
            &input,
            &output,
        )?;
        if std::env::var_os("IPTV_RUST_TRACE_SEGMENTS").is_some() {
            info!(
                ch = %segment.ch,
                livepid = %segment.livepid,
                sequence = segment.sequence,
                input_bytes = input.len(),
                output_bytes = output.len(),
                media_tag_id = %runtime.media_tag_id,
                vmp_tag = %runtime.cmg.vmp_tag(),
                video_pid = stats.video_pid,
                nal_count = stats.nal_count,
                decoded_nals = stats.decoded_nals,
                changed_nals = stats.changed_nals,
                changed_bytes = stats.changed_bytes,
                shorter_nals = stats.shorter_nals,
                reset_count = runtime.reset_count,
                "decrypted TS segment (in-place)"
            );
        }
        let processed = ProcessedSegment {
            bytes: Bytes::from(output),
            stats,
        };
        runtime
            .processed
            .insert(segment.sequence, processed.clone());
        trim_map(
            &mut runtime.processed,
            MEDIA_PROCESSED_MAX_SEGMENTS,
            |sequence, _| *sequence,
        );
        runtime.last_processed_sequence = Some(
            runtime
                .last_processed_sequence
                .map(|last| last.max(segment.sequence))
                .unwrap_or(segment.sequence),
        );
        Ok(processed)
    }

    async fn fetch_media_playlist(&self, playback_url: &str) -> Result<MediaPlaylist> {
        let mut url = playback_url.to_string();
        for depth in 0..3 {
            let text = self
                .http
                .get(&url)
                .header("referer", format!("{ACTIVE_URL}/"))
                .header("user-agent", USER_AGENT)
                .send()
                .await
                .with_context(|| format!("send upstream m3u8 request depth={depth} url={url}"))?
                .error_for_status()
                .with_context(|| format!("upstream m3u8 status error depth={depth} url={url}"))?
                .text()
                .await?;
            let parsed = parse_m3u8(&text, &url)?;
            if !parsed.segments.is_empty() {
                return Ok(MediaPlaylist {
                    url,
                    media_sequence: parsed.media_sequence,
                    segments: parsed.segments,
                });
            }
            let Some(next) = parsed.playlists.first() else {
                return Err(anyhow!("m3u8 has no segments or child playlists: {url}"));
            };
            url = next.clone();
        }
        Err(anyhow!("m3u8 recursion limit exceeded for {playback_url}"))
    }

    async fn update_history(&self, channel: &Channel, playlist: &MediaPlaylist) -> Vec<SegmentRef> {
        let mut state = self.state.lock().await;
        let history = state.history.entry(channel.livepid.clone()).or_default();
        for segment in &playlist.segments {
            if history.iter().any(|item| item.sequence == segment.sequence) {
                continue;
            }
            history.push(SegmentRef {
                id: segment_sequence_id(&channel.livepid, segment.sequence),
                ch: channel.ch.clone(),
                livepid: channel.livepid.clone(),
                url: segment.url.clone(),
                duration: segment.duration,
                sequence: segment.sequence,
            });
        }
        history.sort_by_key(|segment| segment.sequence);
        if history.len() > MEDIA_HISTORY_MAX_SEGMENTS {
            let keep_from = history.len() - MEDIA_HISTORY_MAX_SEGMENTS;
            history.drain(0..keep_from);
        }
        history.clone()
    }

    async fn cached_history(&self, livepid: &str) -> Vec<SegmentRef> {
        self.state
            .lock()
            .await
            .history
            .get(livepid)
            .cloned()
            .unwrap_or_default()
    }

    async fn contiguous_predecessors(
        &self,
        livepid: &str,
        target_sequence: i64,
    ) -> Vec<SegmentRef> {
        let state = self.state.lock().await;
        let Some(history) = state.history.get(livepid) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        let mut expected = target_sequence - 1;
        for segment in history.iter().rev() {
            if segment.sequence >= target_sequence {
                continue;
            }
            if segment.sequence == expected {
                result.push(segment.clone());
                expected -= 1;
                if result.len() >= MEDIA_PLAYLIST_WINDOW_SEGMENTS.saturating_sub(1) {
                    break;
                }
            } else if segment.sequence < expected {
                break;
            }
        }
        result.reverse();
        result
    }

    async fn missing_predecessors(
        &self,
        livepid: &str,
        start_sequence: i64,
        target_sequence: i64,
    ) -> Vec<SegmentRef> {
        let state = self.state.lock().await;
        let Some(history) = state.history.get(livepid) else {
            return Vec::new();
        };
        let by_sequence: HashMap<i64, SegmentRef> = history
            .iter()
            .cloned()
            .map(|segment| (segment.sequence, segment))
            .collect();
        let mut result = Vec::new();
        for sequence in start_sequence..target_sequence {
            let Some(segment) = by_sequence.get(&sequence).cloned() else {
                return result;
            };
            result.push(segment);
        }
        result
    }
}

fn reset_runtime_locked(runtime: &mut ChannelRuntime) -> Result<()> {
    let media_tag_id = new_media_tag_id();
    let mut cmg = CmgRuntime::load_for_page(&runtime.page_url)?;
    cmg.prime(&media_tag_id)?;
    runtime.media_tag_id = media_tag_id;
    runtime.cmg = cmg;
    runtime.video_state = CmgVideoState::default();
    runtime.mux_state = TsMuxState::default();
    runtime.processed.clear();
    runtime.last_processed_sequence = None;
    runtime.reset_count += 1;
    Ok(())
}

fn parse_m3u8(text: &str, base_url: &str) -> Result<ParsedM3u8> {
    let base = Url::parse(base_url).with_context(|| format!("parse m3u8 base url: {base_url}"))?;
    let mut media_sequence = 0i64;
    let mut pending_duration = None;
    let mut segments = Vec::new();
    let mut playlists = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value.trim().parse::<i64>().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            pending_duration = value
                .split(',')
                .next()
                .and_then(|value| value.trim().parse::<f64>().ok());
        } else if line.starts_with('#') {
            continue;
        } else {
            let url = base
                .join(line)
                .with_context(|| format!("resolve m3u8 line against {base_url}: {line}"))?
                .to_string();
            if line.contains(".m3u8") {
                playlists.push(url);
            } else {
                segments.push(ParsedSegment {
                    url,
                    duration: pending_duration.unwrap_or(5.0),
                    sequence: media_sequence + segments.len() as i64,
                });
            }
            pending_duration = None;
        }
    }
    Ok(ParsedM3u8 {
        media_sequence,
        segments,
        playlists,
    })
}

fn error_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join("; caused by: ")
}

fn contiguous_segment_suffix(segments: &[SegmentRef], max_count: usize) -> Vec<SegmentRef> {
    let ordered: Vec<SegmentRef> = segments
        .iter()
        .cloned()
        .rev()
        .take(max_count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut suffix: Vec<SegmentRef> = Vec::new();
    for segment in ordered.into_iter().rev() {
        if suffix
            .first()
            .map(|first| segment.sequence + 1 == first.sequence)
            .unwrap_or(true)
        {
            suffix.insert(0, segment);
        } else {
            break;
        }
    }
    suffix
}

fn playable_segment_window(segments: &[SegmentRef]) -> Vec<SegmentRef> {
    let segments = drop_live_edge_segments(segments, MEDIA_LIVE_EDGE_HOLDBACK_SEGMENTS);
    contiguous_segment_suffix(&segments, MEDIA_PLAYLIST_WINDOW_SEGMENTS)
}

fn drop_live_edge_segments(segments: &[SegmentRef], holdback: usize) -> Vec<SegmentRef> {
    let keep_len = segments.len().saturating_sub(holdback);
    segments.iter().take(keep_len).cloned().collect()
}

fn segment_sequence_id(livepid: &str, sequence: i64) -> String {
    let digest = Sha1::digest(format!("{livepid}:{sequence}").as_bytes());
    hex::encode(digest)[..20].to_string()
}

/// Evict entries until `map` fits `max_size`, removing the entry with the
/// smallest `order_key` (oldest segment) first.
///
/// `HashMap` iteration order is arbitrary, so evicting `keys().next()` would
/// delete a random segment -- possibly one the player is about to request.
fn trim_map<K, V, F>(map: &mut HashMap<K, V>, max_size: usize, order_key: F)
where
    K: Eq + std::hash::Hash + Clone,
    F: Fn(&K, &V) -> i64,
{
    while map.len() > max_size {
        let mut victim: Option<K> = None;
        let mut victim_order = i64::MAX;
        for (key, value) in map.iter() {
            let order = order_key(key, value);
            if order < victim_order {
                victim_order = order;
                victim = Some(key.clone());
            }
        }
        let Some(key) = victim else {
            break;
        };
        map.remove(&key);
    }
}

/// Drop channel runtimes (wasmtime engine + decrypted segments) that have
/// not served a segment for longer than RUNTIME_IDLE_TTL_MS. Keeps memory
/// bounded on small devices when users zap across many channels.
fn evict_idle_runtimes(state: &mut MediaState) {
    let now = now_ms();
    let mut evicted = 0usize;
    state.runtimes.retain(|livepid, runtime| {
        let idle = match runtime.try_lock() {
            // Locked by an in-flight request: keep it.
            Err(_) => false,
            Ok(rt) => now.saturating_sub(rt.last_used_ms) > RUNTIME_IDLE_TTL_MS,
        };
        if idle {
            evicted += 1;
            tracing::debug!(livepid = %livepid, "evicted idle channel runtime");
            false
        } else {
            true
        }
    });
    if evicted > 0 {
        tracing::info!(
            evicted,
            remaining = state.runtimes.len(),
            "evicted idle channel runtimes"
        );
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
}

/// 把 Unix 毫秒格式化为 RFC3339（UTC，带毫秒 Z），用于 #EXT-X-PROGRAM-DATE-TIME。
fn rfc3339_ms(epoch_ms: i64) -> String {
    let ms = epoch_ms.rem_euclid(1000) as u32;
    let secs = epoch_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, se) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y, m, d, h, mi, se, ms
    )
}

/// 由「自 1970-01-01 起的天数」求公历 (年,月,日)（Howard Hinnant civil_from_days 算法）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn new_media_tag_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis();
    now.to_string()
}

/// 用 ffmpeg 做“全量转封装”：输入一段(已解密)TS，输出一段标准新 TS。
async fn ffmpeg_remux(input: &[u8]) -> Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("ffmpeg")
        .args([
            "-hide_banner", "-loglevel", "error",
            // 降低 ffmpeg 启动时的“输入探测”开销（默认会整段读一遍再转封装，CPU/延迟高）
            "-analyzeduration", "0", "-probesize", "400000",
            "-fflags", "+genpts",
            "-f", "mpegts", "-i", "pipe:0",
            "-map", "0", "-c", "copy", "-copyts",
            "-muxdelay", "0", "-muxpreload", "0",
            "-f", "mpegts", "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn ffmpeg")?;
    let mut stdin = child.stdin.take().context("ffmpeg stdin")?;
    let data = input.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&data).await;
        let _ = stdin.shutdown().await;
    });
    let out = child.wait_with_output().await.context("ffmpeg wait")?;
    let _ = writer.await;
    if !out.status.success() {
        anyhow::bail!("ffmpeg remux failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.stdout.is_empty() {
        anyhow::bail!("ffmpeg remux produced empty output");
    }
    Ok(out.stdout)
}

fn dump_segment_if_enabled(meta: SegmentDumpMeta<'_>, input: &[u8], output: &[u8]) -> Result<()> {
    let Some(dir) = std::env::var_os("IPTV_RUST_DUMP_SEGMENTS_DIR") else {
        return Ok(());
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir)?;
    let base = format!(
        "{}-{}-{}",
        sanitize_filename(meta.ch),
        meta.sequence,
        meta.id
    );
    std::fs::write(dir.join(format!("{base}-raw.ts")), input)?;
    std::fs::write(dir.join(format!("{base}-rust.ts")), output)?;
    std::fs::write(
        dir.join(format!("{base}.json")),
        serde_json::to_vec_pretty(&meta)?,
    )?;
    Ok(())
}

fn sanitize_filename(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_media_playlist_segments() {
        let parsed = parse_m3u8(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2.000,\na.ts\n#EXTINF:3.500,\nb.ts\n",
            "https://example.com/live/index.m3u8?x=1",
        )
        .unwrap();
        assert_eq!(parsed.media_sequence, 10);
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].sequence, 10);
        assert_eq!(parsed.segments[1].sequence, 11);
        assert_eq!(parsed.segments[0].url, "https://example.com/live/a.ts");
    }

    #[test]
    fn trim_map_evicts_smallest_order_first() {
        // Key-ordered (like runtime.processed: sequence -> payload).
        let mut by_key: HashMap<i64, i64> = HashMap::new();
        by_key.insert(30, 300);
        by_key.insert(10, 100);
        by_key.insert(20, 200);
        trim_map(&mut by_key, 2, |key, _| *key);
        assert_eq!(by_key.len(), 2);
        assert!(!by_key.contains_key(&10));
        assert!(by_key.contains_key(&20));
        assert!(by_key.contains_key(&30));

        // Value-ordered (like state.segments: id -> SegmentRef with .sequence).
        let mut by_value: HashMap<String, i64> = HashMap::new();
        by_value.insert("newer".to_string(), 30);
        by_value.insert("oldest".to_string(), 10);
        by_value.insert("middle".to_string(), 20);
        trim_map(&mut by_value, 2, |_, value| *value);
        assert_eq!(by_value.len(), 2);
        assert!(!by_value.contains_key("oldest"));
        assert!(by_value.contains_key("middle"));
        assert!(by_value.contains_key("newer"));
    }
}
