use crate::info_plist::{decode_bplist, encode_bplist};
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};

/// AirPlay Remote Control / PlaybackV2 stream type used by iOS 26.4+ / iOS 27 CarPlay Video.
pub const STREAM_TYPE_VIDEO_PLAYBACK: i64 = 130;

/// Client Type UUID advertised by iOS AirPlaySender for CarPlay Video PlaybackV2.
pub const VIDEO_PLAYBACK_CLIENT_UUID: &str = "A6B27562-B43A-4F2D-B75F-82391E250194";

/// Commands sent from the AirPlay receiver to browser WebSocket clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum VideoPlaybackCommand {
    InsertItem {
        uuid: String,
        url: String,
        start_position: f64,
        is_tls_enabled: bool,
        audio_only: bool,
        title: Option<String>,
    },
    RemoveItem {
        uuid: String,
    },
    SetRate {
        rate: f64,
    },
    Seek {
        position: f64,
    },
    Stop,
    AudioOnly {
        enabled: bool,
    },
}

/// Playback status reported back from the browser `<video>` element to iPhone Now Playing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoPlayerReport {
    pub uuid: String,
    /// One of `"loading"`, `"playing"`, `"paused"`, `"stopped"`.
    pub state: String,
    pub position: f64,
    pub duration: f64,
    pub rate: f64,
    pub ready_to_play: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Shared runtime state for the active CarPlay Video PlaybackV2 session.
#[derive(Debug, Clone)]
pub struct VideoPlaybackState {
    pub stream_id: Option<u64>,
    pub allowed: bool,
    pub item_uuid: String,
    pub url: String,
    pub state: String,
    pub position: f64,
    pub duration: f64,
    pub rate: f64,
    pub ready_to_play: bool,
    pub stall_count: i64,
}

impl Default for VideoPlaybackState {
    fn default() -> Self {
        Self {
            stream_id: None,
            allowed: true,
            item_uuid: String::new(),
            url: String::new(),
            state: "stopped".to_string(),
            position: 0.0,
            duration: 0.0,
            rate: 0.0,
            ready_to_play: false,
            stall_count: 0,
        }
    }
}

impl VideoPlaybackState {
    pub fn apply_report(&mut self, report: &VideoPlayerReport) {
        if !report.uuid.is_empty() {
            self.item_uuid = report.uuid.clone();
        }
        self.state = report.state.clone();
        if report.position.is_finite() && report.position >= 0.0 {
            self.position = report.position;
        }
        if report.duration.is_finite() && report.duration >= 0.0 {
            self.duration = report.duration;
        }
        if report.rate.is_finite() {
            self.rate = report.rate;
        }
        self.ready_to_play = report.ready_to_play;
    }
}

/// Encodes a duration/timestamp in seconds as a CoreMedia `CMTime` dictionary.
pub fn cmtime_dict(seconds: f64) -> Value {
    let clamped = if seconds.is_finite() && seconds >= 0.0 {
        seconds
    } else {
        0.0
    };
    let value = (clamped * 1000.0).round() as i64;
    let mut d = Dictionary::new();
    d.insert("value".into(), Value::Integer(value.into()));
    d.insert("timescale".into(), Value::Integer(1000i64.into()));
    d.insert("flags".into(), Value::Integer(1i64.into()));
    d.insert("epoch".into(), Value::Integer(0i64.into()));
    Value::Dictionary(d)
}

/// Extracts a floating-point number in seconds from either a plist Real/Integer or CMTime dict.
pub fn extract_seconds(val: &Value) -> Option<f64> {
    if let Some(f) = val.as_real() {
        return Some(f);
    }
    if let Some(i) = val.as_signed_integer() {
        return Some(i as f64);
    }
    if let Some(u) = val.as_unsigned_integer() {
        return Some(u as f64);
    }
    if let Value::Dictionary(d) = val {
        let v = d.get("value").and_then(|x| x.as_signed_integer())? as f64;
        let ts = d
            .get("timescale")
            .and_then(|x| x.as_signed_integer())
            .unwrap_or(1) as f64;
        if ts > 0.0 {
            return Some(v / ts);
        }
    }
    None
}

/// Builds the inner `playbackInfo` dictionary expected by AirPlaySender / Now Playing.
pub fn build_playback_info_dict(st: &VideoPlaybackState) -> Dictionary {
    let mut info = Dictionary::new();
    if !st.item_uuid.is_empty() {
        let mut item = Dictionary::new();
        item.insert("uuid".into(), Value::String(st.item_uuid.clone()));
        info.insert("item".into(), Value::Dictionary(item));
    }
    info.insert("readyToPlay".into(), Value::Boolean(st.ready_to_play));
    info.insert("duration".into(), cmtime_dict(st.duration));
    info.insert("position".into(), cmtime_dict(st.position));
    info.insert("rate".into(), Value::Real(st.rate));
    info.insert("playbackState".into(), Value::String(st.state.clone()));
    info.insert(
        "playbackLikelyToKeepUp".into(),
        Value::Boolean(st.ready_to_play),
    );
    info.insert("playbackBufferFull".into(), Value::Boolean(false));
    info.insert(
        "playbackBufferEmpty".into(),
        Value::Boolean(!st.ready_to_play),
    );
    info.insert("stallCount".into(), Value::Integer(st.stall_count.into()));

    let mut range = Dictionary::new();
    range.insert("start".into(), cmtime_dict(0.0));
    range.insert("duration".into(), cmtime_dict(st.duration));
    let ranges = Value::Array(vec![Value::Dictionary(range)]);
    info.insert("seekableTimeRanges".into(), ranges.clone());
    info.insert("loadedTimeRanges".into(), ranges);
    info
}

/// Wraps an inner PlaybackV2 player dictionary in AirPlayReceiver's two-layer `{params: {data: bplist}}` envelope.
pub fn wrap_stream130_envelope(inner: &Value) -> Value {
    let data = encode_bplist(inner);
    let mut params = Dictionary::new();
    params.insert("data".into(), Value::Data(data));
    let mut outer = Dictionary::new();
    outer.insert("params".into(), Value::Dictionary(params));
    Value::Dictionary(outer)
}

/// Unpacks an incoming stream-130 `POST /command` payload (`{params: {data: <bplist>}}` or direct dict).
pub fn unpack_stream130_command(outer: &Dictionary) -> Option<(Option<String>, Dictionary)> {
    let inner_dict = if let Some(Value::Data(raw)) = outer
        .get("params")
        .and_then(|v| v.as_dictionary())
        .and_then(|p| p.get("data"))
    {
        match decode_bplist(raw).ok()? {
            Value::Dictionary(d) => d,
            _ => return None,
        }
    } else if outer.contains_key("type") {
        outer.clone()
    } else {
        return None;
    };

    let msg_id = inner_dict
        .get("messageID")
        .or_else(|| inner_dict.get("messageId"))
        .and_then(|v| v.as_string())
        .map(|s| s.to_string());
    Some((msg_id, inner_dict))
}

/// Builds the synchronous `playbackInfo` reply plist for `POST /command`.
pub fn build_playback_info_response(
    message_id: Option<&str>,
    st: &VideoPlaybackState,
) -> Value {
    let mut inner = Dictionary::new();
    inner.insert("type".into(), Value::String("playbackInfo".into()));
    inner.insert("kind".into(), Value::String("response".into()));
    if let Some(id) = message_id {
        inner.insert("messageID".into(), Value::String(id.into()));
    }
    inner.insert(
        "info".into(),
        Value::Dictionary(build_playback_info_dict(st)),
    );
    wrap_stream130_envelope(&Value::Dictionary(inner))
}

/// Builds a fast-fail error response (e.g. for FairPlay `streamingKey` / `authorizeItem` so iPhone doesn't stall 8s).
pub fn build_error_response(message_id: Option<&str>, domain: &str, code: i64) -> Value {
    let mut err = Dictionary::new();
    err.insert("domain".into(), Value::String(domain.into()));
    err.insert("code".into(), Value::Integer(code.into()));

    let mut inner = Dictionary::new();
    inner.insert("type".into(), Value::String("error".into()));
    inner.insert("kind".into(), Value::String("response".into()));
    if let Some(id) = message_id {
        inner.insert("messageID".into(), Value::String(id.into()));
    }
    inner.insert("error".into(), Value::Dictionary(err));
    wrap_stream130_envelope(&Value::Dictionary(inner))
}

/// Builds an upstream `playbackState` event sent over the reverse event channel with `X-Apple-StreamID`.
pub fn build_playback_state_event(
    st: &VideoPlaybackState,
    name: &str,
    reason: Option<&str>,
) -> Value {
    let mut inner = Dictionary::new();
    inner.insert("type".into(), Value::String("playbackState".into()));
    inner.insert("name".into(), Value::String(name.into()));
    if !st.item_uuid.is_empty() {
        let mut item = Dictionary::new();
        item.insert("uuid".into(), Value::String(st.item_uuid.clone()));
        inner.insert("item".into(), Value::Dictionary(item));
    }
    if let Some(r) = reason {
        inner.insert("reason".into(), Value::String(r.into()));
    }
    inner.insert(
        "params".into(),
        Value::Dictionary(build_playback_info_dict(st)),
    );
    wrap_stream130_envelope(&Value::Dictionary(inner))
}

/// Builds the top-level CarPlay permission event `{type: "setVideoPlaybackAllowed", params: {...}}`.
pub fn build_set_video_playback_allowed(allowed: bool) -> Value {
    let mut params = Dictionary::new();
    params.insert("videoPlaybackAllowed".into(), Value::Boolean(allowed));
    params.insert("playbackStatus".into(), Value::String("video".into()));
    let mut dict = Dictionary::new();
    dict.insert(
        "type".into(),
        Value::String("setVideoPlaybackAllowed".into()),
    );
    dict.insert("params".into(), Value::Dictionary(params));
    Value::Dictionary(dict)
}

/// Extracts a `VideoPlaybackCommand::InsertItem` from an inner `insertPlayQueueItem` dictionary.
pub fn parse_insert_play_queue_item(inner: &Dictionary) -> Option<VideoPlaybackCommand> {
    let item = inner.get("item").and_then(|v| v.as_dictionary())?;
    let uuid = item
        .get("uuid")
        .and_then(|v| v.as_string())
        .unwrap_or("item-0")
        .to_string();
    let url = item
        .get("Content-Location")
        .or_else(|| item.get("HLS-Content-Location"))
        .or_else(|| item.get("Offline-HLS-Content-Location"))
        .and_then(|v| v.as_string())?
        .to_string();
    let start_position = item
        .get("Start-Position-Seconds")
        .or_else(|| item.get("Start-Position"))
        .and_then(extract_seconds)
        .unwrap_or(0.0);
    let is_tls_enabled = item
        .get("IsTLSEnabled")
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    let audio_only = item
        .get("audioOnly")
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    let title = inner
        .get("metadata")
        .and_then(|v| v.as_dictionary())
        .and_then(|m| m.get("title").or_else(|| m.get("name")))
        .and_then(|v| v.as_string())
        .map(|s| s.to_string());

    Some(VideoPlaybackCommand::InsertItem {
        uuid,
        url,
        start_position,
        is_tls_enabled,
        audio_only,
        title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_unpacks_two_layer_stream130_insert_item() {
        let mut item = Dictionary::new();
        item.insert("uuid".into(), Value::String("vid-123".into()));
        item.insert(
            "Content-Location".into(),
            Value::String("https://example.com/movie.m3u8".into()),
        );
        item.insert("Start-Position-Seconds".into(), Value::Real(42.5));
        item.insert("IsTLSEnabled".into(), Value::Boolean(false));

        let mut inner = Dictionary::new();
        inner.insert("type".into(), Value::String("insertPlayQueueItem".into()));
        inner.insert("messageID".into(), Value::String("msg-1".into()));
        inner.insert("item".into(), Value::Dictionary(item));

        let envelope = wrap_stream130_envelope(&Value::Dictionary(inner));
        let outer = envelope.as_dictionary().unwrap();
        let (msg_id, unpacked) = unpack_stream130_command(outer).unwrap();
        assert_eq!(msg_id.as_deref(), Some("msg-1"));
        assert_eq!(
            unpacked.get("type").and_then(|v| v.as_string()),
            Some("insertPlayQueueItem")
        );

        let cmd = parse_insert_play_queue_item(&unpacked).unwrap();
        match cmd {
            VideoPlaybackCommand::InsertItem {
                uuid,
                url,
                start_position,
                is_tls_enabled,
                audio_only,
                ..
            } => {
                assert_eq!(uuid, "vid-123");
                assert_eq!(url, "https://example.com/movie.m3u8");
                assert!((start_position - 42.5).abs() < 1e-6);
                assert!(!is_tls_enabled);
                assert!(!audio_only);
            }
            _ => panic!("expected InsertItem"),
        }
    }

    #[test]
    fn builds_valid_playback_info_response_and_cmtime() {
        let mut st = VideoPlaybackState::default();
        st.item_uuid = "vid-99".into();
        st.state = "playing".into();
        st.position = 12.345;
        st.duration = 120.0;
        st.rate = 1.0;
        st.ready_to_play = true;

        let resp = build_playback_info_response(Some("m-42"), &st);
        let (_, unpacked) = unpack_stream130_command(resp.as_dictionary().unwrap()).unwrap();
        assert_eq!(
            unpacked.get("type").and_then(|v| v.as_string()),
            Some("playbackInfo")
        );
        let info = unpacked.get("info").and_then(|v| v.as_dictionary()).unwrap();
        let pos = extract_seconds(info.get("position").unwrap()).unwrap();
        assert!((pos - 12.345).abs() < 0.002);
    }
}
