//! `peregrinus-bridge` — bridges `FEN1` (`peregrinus-wire`), `fresco-client` Path A,
//! Tabula clipboard, Lyra audio, Monstrator link validation, and headless CLI execution.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod cli;
pub mod error;
pub mod fresco;
pub mod lyra;
pub mod mock_guest;
pub mod monstrator;
pub mod pixel;
pub mod shm;
pub mod tabula;

pub use cli::{run_cli_bundle, CliGuestBackend};
pub use error::BridgeError;
pub use fresco::{
    ClipboardOutcome, FrescoBridge, FrescoBridgeConfig, GuestMemoryReader, SliceGuestMemory,
};
pub use lyra::{
    default_lyra_socket, encode_vaud, open_lyra_sink_if_granted, pump_vaud_stream,
    read_vaud_record, AudioSink, LyraAudioSink, SilenceSink, VaudRecord, JAILED_LYRA_SOCKET,
    LYRA_SOCKET_ENV, VAAHANA_AUDIO_SOCK_ENV,
};
pub use mock_guest::{
    run_mock_guest_on_stream, run_mock_gui_bundle, MockCliGuestBackend, MockGuestReport,
    MockGuestScenario,
};
pub use monstrator::{
    default_socket_path as default_monstrator_socket, open_url, open_url_on_stream,
    validate_http_url, JAILED_MONSTRATOR_SOCKET, MAX_URL_LEN, MONSTRATOR_SOCKET_ENV,
};
pub use pixel::{
    convert_to_rgba8, extract_subrect_rgba8, plan_horizontal_bands, HorizontalBand, TextureBudget,
    MAX_BAND_BYTES, MAX_TEXTURE_BYTES,
};
pub use shm::{
    validate_shm_fd_metadata, SealedShmBuffer, ShmSlotRing, MAX_RING_BUFFERS, MIN_RING_BUFFERS,
    REQUIRED_SHM_SEALS,
};
pub use tabula::{
    default_socket_path as default_tabula_socket, TabulaClient, JAILED_TABULA_SOCKET,
    MAX_CLIPBOARD_BYTES, TABULA_SOCKET_ENV,
};
