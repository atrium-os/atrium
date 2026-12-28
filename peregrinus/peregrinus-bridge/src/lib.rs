//! `peregrinus-bridge` — bridges `FEN1` (`peregrinus-wire`), `fresco-client` Path A,
//! Tabula clipboard, Lyra audio, Monstrator link validation, and headless CLI execution.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod cli;
pub mod error;
pub mod forum_menu;
pub mod fresco;
pub mod lyra;
pub mod mock_guest;
pub mod monstrator;
pub mod pixel;
pub mod scene_v2;
pub mod shm;
pub mod tabula;
pub mod text;

pub use cli::{run_cli_bundle, CliGuestBackend};
pub use error::BridgeError;
pub use forum_menu::{default_socket_path as default_forum_menu_socket, ForumMenuClient};
pub use fresco::{
    ClipboardOutcome, FrescoBridge, FrescoBridgeConfig, GuestMemoryReader, SliceGuestMemory,
};
pub use scene_v2::{
    MAX_V2_FONTS_PER_CONN, MAX_V2_GROUPS_PER_WINDOW, MAX_V2_GROUP_DEPTH,
    MAX_V2_NODES_PER_WINDOW, MAX_V2_POPUPS_PER_CONN,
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
    convert_to_rgba8, extract_subrect_r8, extract_subrect_rgba8, plan_horizontal_bands,
    HorizontalBand, TextureBudget, MAX_BAND_BYTES, MAX_TEXTURE_BYTES,
};
pub use shm::{
    validate_shm_fd_metadata, SealedShmBuffer, ShmSlotRing, MAX_RING_BUFFERS, MIN_RING_BUFFERS,
    REQUIRED_SHM_SEALS,
};
pub use tabula::{
    default_socket_path as default_tabula_socket, TabulaClient, JAILED_TABULA_SOCKET,
    MAX_CLIPBOARD_BYTES, TABULA_SOCKET_ENV,
};

#[cfg(kani)]
mod verification {
    use crate::lyra::{vaud_hello_body, VAUD_MAGIC};
    use crate::pixel::{
        compute_band_at, compute_band_geometry, compute_budget_reserve, MAX_TEXTURE_BYTES,
    };
    use crate::shm::{validate_shm_fd_metadata, REQUIRED_SHM_SEALS};
    use peregrinus_wire::MAX_SURFACE_DIM;

    #[kani::proof]
    fn prove_shm_fd_metadata_fail_closed() {
        let actual: u64 = kani::any();
        let expected: u64 = kani::any();
        let seals: i32 = kani::any();
        if validate_shm_fd_metadata(actual, expected, seals).is_ok() {
            assert!(expected >= 1 && expected <= MAX_TEXTURE_BYTES);
            assert_eq!(actual, expected);
            assert_eq!(seals & REQUIRED_SHM_SEALS, REQUIRED_SHM_SEALS);
        }
    }

    #[kani::proof]
    fn prove_texture_budget_reserve_bounds() {
        let total: u64 = kani::any();
        let old: u64 = kani::any();
        let new_bytes: u64 = kani::any();
        if let Ok(next) = compute_budget_reserve(total, old, new_bytes) {
            assert!(old <= total);
            assert!(next <= MAX_TEXTURE_BYTES);
            assert_eq!(next, (total - old) + new_bytes);
        }
    }

    #[kani::proof]
    fn prove_band_geometry_and_step_bounds() {
        let width: u32 = kani::any();
        let height: u32 = kani::any();
        let y: u32 = kani::any();
        let band_index: u32 = kani::any();
        // Also prove small max_band_bytes rejects any row exceeding it cleanly.
        let small_cap: usize = kani::any();
        kani::assume(small_cap < 4);
        assert!(compute_band_geometry(width, height, small_cap).is_err());

        let max_band_bytes = crate::pixel::MAX_BAND_BYTES;
        if let Ok((row_bytes, rows_per_band)) =
            compute_band_geometry(width, height, max_band_bytes)
        {
            assert!(width >= 1 && width <= MAX_SURFACE_DIM);
            assert!(height >= 1 && height <= MAX_SURFACE_DIM);
            assert!(row_bytes >= 4 && row_bytes <= max_band_bytes);
            assert!(rows_per_band >= 1);
            if let Ok(band) = compute_band_at(band_index, y, height, row_bytes, rows_per_band) {
                assert!(band.height >= 1 && band.height <= rows_per_band);
                assert!(y + band.height <= height);
                assert!(band.byte_len <= max_band_bytes);
            }
        }
    }

    #[kani::proof]
    fn prove_vaud_hello_body_layout() {
        let b = vaud_hello_body();
        assert_eq!(&b[0..4], &VAUD_MAGIC);
    }
}
