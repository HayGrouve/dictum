//! What the user can see and hear: the tray icon state, the indicator and audio cues.

// Also built into the build script (for the app icon), so it uses nothing else of the crate.

/// The tray icon's state. `…Polish` is a dictation whose text will be polished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Loading,
    Ready,
    Recording,
    RecordingPolish,
    Transcribing,
    TranscribingPolish,
    Error,
}

impl Status {
    /// Every state, each with its own icon.
    pub const ALL: [Status; 7] = [
        Status::Loading,
        Status::Ready,
        Status::Recording,
        Status::RecordingPolish,
        Status::Transcribing,
        Status::TranscribingPolish,
        Status::Error,
    ];
}

/// Colours (sRGB) the tray icons and the indicator share: plain dictation is red while
/// listening and amber while waiting for its text (the tray uses a darker amber, see `icons.rs`);
/// a polished prompt is violet, which reads on the indicator's dark pill and carries a white
/// glyph on a tray disc. Messages on screen carry a blue dot, or an amber one if something went
/// wrong (never red: nothing is being recorded).
pub const RED: [u8; 3] = [0xe5, 0x48, 0x4d];
pub const AMBER: [u8; 3] = [0xf5, 0x9e, 0x0b];
pub const VIOLET: [u8; 3] = [0x8b, 0x5c, 0xf6];
#[allow(dead_code)] // not used by the build script
pub const BLUE: [u8; 3] = [0x38, 0xbd, 0xf8];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    Start,
    Stop,
    Lock,
    Cancel,
    Error,
}
