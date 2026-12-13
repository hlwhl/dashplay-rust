use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Lifecycle state of the CarPlay AirPlay/Bluetooth bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    BluetoothInviting,
    AirPlayConnecting,
    Streaming,
    /// Browser disconnected temporarily (e.g., Tesla fullscreen redirect through v.qq.com -> 1905);
    /// AirPlay session stays alive during the grace window for instant resume.
    HeldForReload,
    Reconnecting,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::BluetoothInviting => "bluetooth_inviting",
            Self::AirPlayConnecting => "airplay_connecting",
            Self::Streaming => "streaming",
            Self::HeldForReload => "held_for_reload",
            Self::Reconnecting => "reconnecting",
        }
    }
}

/// Tracks browser attachments and manages the `SessionHold` grace period for Tesla fullscreen reloads.
#[derive(Debug)]
pub struct SessionCoordinator {
    state: SessionState,
    hold_duration: Duration,
    hold_started_at: Option<Instant>,
    active_clients: usize,
    force_keyframe_pending: bool,
}

impl SessionCoordinator {
    pub fn new(hold_duration: Duration) -> Self {
        Self {
            state: SessionState::Idle,
            hold_duration,
            hold_started_at: None,
            active_clients: 0,
            force_keyframe_pending: false,
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    pub fn active_clients(&self) -> usize {
        self.active_clients
    }

    /// Called when an upstream iPhone AirPlay stream becomes active.
    pub fn on_iphone_stream_started(&mut self) {
        if self.active_clients > 0 {
            self.state = SessionState::Streaming;
            self.hold_started_at = None;
        } else {
            // No browser page is open yet; hold briefly and release if still unused.
            self.state = SessionState::HeldForReload;
            self.hold_started_at = Some(Instant::now());
        }
        self.force_keyframe_pending = true;
    }

    /// Called when the upstream iPhone AirPlay session disconnects.
    pub fn on_iphone_disconnected(&mut self) {
        self.state = SessionState::Idle;
        self.hold_started_at = None;
        self.force_keyframe_pending = false;
    }

    /// Called when the browser signals an upcoming fullscreen redirect before unloading.
    pub fn on_fullscreen_redirect_intent(&mut self) {
        if matches!(self.state, SessionState::Streaming | SessionState::Idle) {
            self.state = SessionState::HeldForReload;
            self.hold_started_at = Some(Instant::now());
        }
    }

    /// Called when a browser WebSocket connects. Returns true if an immediate Force Keyframe
    /// should be requested from the iPhone for instant screen recovery.
    pub fn on_client_connected(&mut self) -> bool {
        self.active_clients += 1;
        let resumed_from_hold = self.state == SessionState::HeldForReload;
        if resumed_from_hold {
            self.state = SessionState::Streaming;
            self.hold_started_at = None;
        }
        self.force_keyframe_pending = true;
        resumed_from_hold || self.state == SessionState::Streaming
    }

    /// Called when a browser WebSocket disconnects.
    pub fn on_client_disconnected(&mut self) {
        self.active_clients = self.active_clients.saturating_sub(1);
        if self.active_clients == 0 && self.state == SessionState::Streaming {
            // Enter grace period automatically so even unexpected reloads/fullscreen jumps
            // do not immediately tear down the iPhone AirPlay session.
            self.state = SessionState::HeldForReload;
            self.hold_started_at = Some(Instant::now());
        }
    }

    /// Periodic tick to expire held sessions once the grace window elapses.
    /// Returns true if the upstream AirPlay session should be released.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.state == SessionState::HeldForReload && self.active_clients == 0 {
            if let Some(started) = self.hold_started_at {
                if now.saturating_duration_since(started) >= self.hold_duration {
                    self.state = SessionState::Idle;
                    self.hold_started_at = None;
                    return true;
                }
            }
        }
        false
    }

    pub fn take_force_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.force_keyframe_pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_session_across_fullscreen_redirect_and_requests_keyframe_on_resume() {
        let mut coord = SessionCoordinator::new(Duration::from_secs(10));
        coord.on_client_connected();
        coord.on_iphone_stream_started();
        let _ = coord.take_force_keyframe_request();

        // User taps Tesla Fullscreen -> browser notifies intent and unloads WSS
        coord.on_fullscreen_redirect_intent();
        coord.on_client_disconnected();
        assert_eq!(coord.state(), SessionState::HeldForReload);

        // Within grace window: session stays alive
        assert!(!coord.tick(Instant::now() + Duration::from_secs(4)));
        assert_eq!(coord.state(), SessionState::HeldForReload);

        // Fullscreen page reconnects -> resumes immediately and requests IDR keyframe
        let should_force_kf = coord.on_client_connected();
        assert!(should_force_kf);
        assert_eq!(coord.state(), SessionState::Streaming);
        assert!(coord.take_force_keyframe_request());
    }

    #[test]
    fn releases_session_after_hold_grace_expires() {
        let mut coord = SessionCoordinator::new(Duration::from_secs(10));
        coord.on_client_connected();
        coord.on_iphone_stream_started();
        coord.on_client_disconnected();

        let expired = coord.tick(Instant::now() + Duration::from_secs(11));
        assert!(expired);
        assert_eq!(coord.state(), SessionState::Idle);
    }
}
