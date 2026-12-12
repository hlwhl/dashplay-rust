use crate::hid;
use base64::Engine;
use plist::{Dictionary, Value};
use std::io::Cursor;

pub const MAIN_DISPLAY_UUID: &str = "b7e6c5a0-1111-4000-8000-000000000001";
pub const STREAM_TYPE_MAIN_SCREEN: i64 = 110;

const CARPLAY_FEATURES: u64 = 0x615653aee2;
const CARPLAY_AUDIO_FEATURES: u64 = 0x10004540a00;
const CARPLAY_FEATURES_NO_AUDIO: u64 = CARPLAY_FEATURES & !CARPLAY_AUDIO_FEATURES;
/// AirPlay Video (bit 0) | SupportsTLS_PSK / local media fetch (bit 35) | SupportsAirPlayVideoV2 (bit 49)
const AIRPLAY_VIDEO_V2_FEATURES: u64 = (1u64 << 0) | (1u64 << 35) | (1u64 << 49);

pub fn compute_features_bitmask(cfg: &AirPlayServerConfig) -> u64 {
    let mut f = if cfg.disable_audio_output {
        CARPLAY_FEATURES_NO_AUDIO
    } else {
        CARPLAY_FEATURES
    };
    if cfg.video_playback {
        f |= AIRPLAY_VIDEO_V2_FEATURES;
    }
    f
}

#[derive(Debug, Clone)]
pub struct AirPlayServerConfig {
    pub device_name: String,
    pub model: String,
    pub manufacturer: String,
    pub source_version: String,
    pub device_id: String,
    pub bt_mac: String,
    pub width_pixels: u32,
    pub height_pixels: u32,
    pub width_physical_mm: u32,
    pub max_fps: u32,
    pub disable_audio_output: bool,
    pub hevc: bool,
    pub video_playback: bool,
    pub right_hand_drive: bool,
}

impl Default for AirPlayServerConfig {
    fn default() -> Self {
        Self {
            device_name: "DashPlay-Rust".into(),
            model: "DashPlay1,1".into(),
            manufacturer: "DashPlay".into(),
            source_version: "377.40.00".into(),
            device_id: "02:50:74:FC:77:01".into(),
            bt_mac: "02:50:74:FC:77:01".into(),
            width_pixels: 1280,
            height_pixels: 720,
            width_physical_mm: 240,
            max_fps: 60,
            disable_audio_output: true,
            hevc: false,
            video_playback: true,
            right_hand_drive: false,
        }
    }
}

pub fn encode_bplist(val: &Value) -> Vec<u8> {
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, val).expect("bplist serialization failed");
    buf
}

pub fn decode_bplist(data: &[u8]) -> Result<Value, plist::Error> {
    plist::from_reader(Cursor::new(data))
}

/// Builds the complete `/info` binary plist response expected by iOS CarPlay.
pub fn build_info_plist(cfg: &AirPlayServerConfig) -> Value {
    let features = compute_features_bitmask(cfg);

    let height_physical_mm =
        ((cfg.width_physical_mm as f64) * (cfg.height_pixels as f64) / (cfg.width_pixels.max(1) as f64))
            .round()
            .max(60.0) as i64;

    let mut safe_area = Dictionary::new();
    safe_area.insert("widthPixels".into(), Value::Integer(cfg.width_pixels.into()));
    safe_area.insert("heightPixels".into(), Value::Integer(cfg.height_pixels.into()));
    safe_area.insert("originXPixels".into(), Value::Integer(0.into()));
    safe_area.insert("originYPixels".into(), Value::Integer(0.into()));
    safe_area.insert("drawUIOutsideSafeArea".into(), Value::Boolean(true));

    let mut view_area = Dictionary::new();
    view_area.insert("widthPixels".into(), Value::Integer(cfg.width_pixels.into()));
    view_area.insert("heightPixels".into(), Value::Integer(cfg.height_pixels.into()));
    view_area.insert("originXPixels".into(), Value::Integer(0.into()));
    view_area.insert("originYPixels".into(), Value::Integer(0.into()));
    view_area.insert("safeArea".into(), Value::Dictionary(safe_area));

    let mut display = Dictionary::new();
    display.insert("uuid".into(), Value::String(MAIN_DISPLAY_UUID.into()));
    display.insert("type".into(), Value::Integer(STREAM_TYPE_MAIN_SCREEN.into()));
    display.insert("maxFPS".into(), Value::Integer(cfg.max_fps.into()));
    display.insert("widthPixels".into(), Value::Integer(cfg.width_pixels.into()));
    display.insert("heightPixels".into(), Value::Integer(cfg.height_pixels.into()));
    display.insert(
        "widthPhysical".into(),
        Value::Integer((cfg.width_physical_mm as i64).into()),
    );
    display.insert("heightPhysical".into(), Value::Integer(height_physical_mm.into()));
    // High-fidelity touch (0x08) | Knobs (0x02)
    display.insert("features".into(), Value::Integer(0x0a.into()));
    display.insert("primaryInputDevice".into(), Value::Integer(1.into()));
    display.insert(
        "viewAreas".into(),
        Value::Array(vec![Value::Dictionary(view_area)]),
    );
    display.insert("initialViewArea".into(), Value::Integer(0.into()));

    let mut res_screen = Dictionary::new();
    res_screen.insert("resourceID".into(), Value::Integer(1.into()));
    res_screen.insert("transferType".into(), Value::Integer(1.into()));
    res_screen.insert("transferPriority".into(), Value::Integer(100.into()));
    res_screen.insert("takeConstraint".into(), Value::Integer(100.into()));
    res_screen.insert("borrowConstraint".into(), Value::Integer(100.into()));
    res_screen.insert("unborrowConstraint".into(), Value::Integer(100.into()));

    let mut res_audio = res_screen.clone();
    res_audio.insert("resourceID".into(), Value::Integer(2.into()));

    let mut app_state_2 = Dictionary::new();
    app_state_2.insert("appStateID".into(), Value::Integer(2.into()));
    app_state_2.insert("state".into(), Value::Boolean(false));

    let mut app_state_1 = Dictionary::new();
    app_state_1.insert("appStateID".into(), Value::Integer(1.into()));
    app_state_1.insert("speechMode".into(), Value::Integer((-1).into()));

    let mut app_state_3 = Dictionary::new();
    app_state_3.insert("appStateID".into(), Value::Integer(3.into()));
    app_state_3.insert("state".into(), Value::Boolean(false));

    let mut modes = Dictionary::new();
    modes.insert(
        "resources".into(),
        Value::Array(vec![
            Value::Dictionary(res_screen),
            Value::Dictionary(res_audio),
        ]),
    );
    modes.insert(
        "appStates".into(),
        Value::Array(vec![
            Value::Dictionary(app_state_2),
            Value::Dictionary(app_state_1),
            Value::Dictionary(app_state_3),
        ]),
    );

    let mut info = Dictionary::new();
    info.insert(
        "sourceVersion".into(),
        Value::String(cfg.source_version.clone()),
    );
    info.insert("features".into(), Value::Integer(features.into()));
    info.insert("statusFlags".into(), Value::Integer(4.into()));
    info.insert("model".into(), Value::String(cfg.model.clone()));
    info.insert(
        "manufacturer".into(),
        Value::String(cfg.manufacturer.clone()),
    );
    info.insert("deviceID".into(), Value::String(cfg.device_id.clone()));
    info.insert(
        "bluetoothIDs".into(),
        Value::Array(vec![Value::String(cfg.bt_mac.clone())]),
    );
    info.insert("name".into(), Value::String(cfg.device_name.clone()));
    info.insert(
        "rightHandDrive".into(),
        Value::Boolean(cfg.right_hand_drive),
    );
    info.insert("keepAliveLowPower".into(), Value::Boolean(false));
    info.insert("keepAliveSendStatsAsBody".into(), Value::Boolean(false));
    info.insert("modes".into(), Value::Dictionary(modes));
    info.insert(
        "extendedFeatures".into(),
        Value::Array(vec![
            Value::String("vocoderInfo".into()),
            Value::String("enhancedRequestCarUI".into()),
        ]),
    );
    info.insert(
        "displays".into(),
        Value::Array(vec![Value::Dictionary(display)]),
    );
    info.insert("enablesUIAppearance".into(), Value::Boolean(true));
    info.insert("enablesMapAppearance".into(), Value::Boolean(true));
    info.insert(
        "hidDevices".into(),
        Value::Array(vec![
            hid::touch_hid_device(cfg.width_pixels, cfg.height_pixels, MAIN_DISPLAY_UUID),
            hid::knob_hid_device(MAIN_DISPLAY_UUID),
            hid::media_hid_device(MAIN_DISPLAY_UUID),
            hid::telephony_hid_device(MAIN_DISPLAY_UUID),
        ]),
    );
    if cfg.hevc {
        info.insert("hevcInfo".into(), Value::Dictionary(Dictionary::new()));
    }
    if cfg.video_playback {
        // Little-endian extended AirPlay feature bitmap (APSFeaturesHasFeature: byte n/8, bit n%8):
        // bit 0 (Video), bit 35 (SupportsTLS_PSK), bit 49 (SupportsAirPlayVideoV2), bit 70 (SupportsOverlayUI)
        let mut ex = [0u8; 10];
        for bit in [0usize, 35, 49, 70] {
            ex[bit / 8] |= 1u8 << (bit % 8);
        }
        let features_ex_b64 = base64::engine::general_purpose::STANDARD.encode(ex);

        let mut vp_info = Dictionary::new();
        vp_info.insert("videoPlaybackAllowed".into(), Value::Boolean(true));
        vp_info.insert("featuresEx".into(), Value::String(features_ex_b64));
        info.insert("videoPlaybackInfo".into(), Value::Dictionary(vp_info));

        let mut caps = Dictionary::new();
        caps.insert("supportsFPSSecureStop".into(), Value::Boolean(false));
        caps.insert("supportsOfflineHLS".into(), Value::Boolean(false));
        caps.insert("supportsStopAtEndOfQueue".into(), Value::Boolean(true));
        caps.insert(
            "supportsUIForAudioOnlyContent".into(),
            Value::Boolean(false),
        );
        caps.insert("supportsV2ArtworkMetadata".into(), Value::Boolean(true));
        info.insert("playbackCapabilities".into(), Value::Dictionary(caps));
    }
    Value::Dictionary(info)
}

pub fn force_keyframe_command() -> Value {
    let mut dict = Dictionary::new();
    dict.insert("type".into(), Value::String("forceKeyFrame".into()));
    Value::Dictionary(dict)
}

pub fn hid_report_command(uid: u32, report: Vec<u8>) -> Value {
    let mut dict = Dictionary::new();
    dict.insert("type".into(), Value::String("hidSendReport".into()));
    dict.insert("uuid".into(), Value::String(format!("{uid:x}")));
    dict.insert("hidReport".into(), Value::Data(report));
    Value::Dictionary(dict)
}

pub fn night_mode_command(night: bool) -> Value {
    let mut params = Dictionary::new();
    params.insert("nightMode".into(), Value::Boolean(night));
    let mut dict = Dictionary::new();
    dict.insert("type".into(), Value::String("setNightMode".into()));
    dict.insert("params".into(), Value::Dictionary(params));
    Value::Dictionary(dict)
}
