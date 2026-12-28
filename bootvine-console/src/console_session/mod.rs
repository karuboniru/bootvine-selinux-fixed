mod backend;
pub mod console_takeover;
#[cfg(feature = "fontconfig")]
pub mod fontconfig_library;
mod handoff;
#[cfg(feature = "fontconfig")]
pub mod initrd_font_files;
pub mod live_runtime;
pub mod origin_reading;
pub mod saved_console_state;
pub mod screen_loop;
mod stable_descriptor_registration;
pub mod stream_sources;
pub mod terminal_font_coverage;
pub(crate) mod virtual_console_ioctls;
pub mod watch_loop;
