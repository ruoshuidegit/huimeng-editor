//! 慧梦剪辑内核。可选本地分析须经应用级独立授权。
//!
//! All media probing, deterministic waste detection, 9-grid contact sheet
//! generation, 2x supersampled PNG rasterization, transactional draft edits,
//! hardware-accelerated rendering, Jianying draft export, loopback IPC,
//! MCP server, and agent setup live here without any dependency on Tauri.

pub mod agent_setup;
pub mod agent_status;
pub mod artwork;
pub mod audio_finish;
pub mod cast_intro;
pub mod cloud;
pub(crate) mod intro_faces;
pub mod automix;
mod av_measure;
mod av_remux;
pub mod av_sync;
pub mod shot_qc;
mod shot_picture;
mod shot_sound;
mod shot_repair;
pub(crate) mod delivery;
pub mod draft;
#[cfg(test)]
mod phase_zero;
pub mod dialogue;
pub mod dubbing;
pub mod entitlement;
pub mod ffmpeg;
pub mod graphics;
pub mod jianying;
pub mod live;
pub mod mcp;
pub mod model;
pub mod music_align;
pub mod music_audit;
pub mod post_finish;
pub mod projects;
pub mod render;
pub(crate) mod render_store;
pub mod rhythm;
pub mod rpc;
pub mod scoring;
pub mod script_context;
pub(crate) mod secure_store;
pub mod separation;
pub mod server;
mod codex_cut;
mod codex_runner;
pub(crate) mod script_analysis;
pub mod smart_polish;
pub mod sound_library;
pub mod speed_apply;
pub mod speed_media;
pub mod speed_policy;
pub mod stems;
pub mod storage;
pub mod story_music;
pub mod styles;
pub mod subtitles;
pub(crate) mod tls_pinning;
pub mod toolbox;
pub mod time_map;
pub mod trim;

pub mod workspace;
pub mod review;
pub mod media_index;
pub mod regression;
pub mod queue;
pub mod sync_preview;
#[cfg(test)]
mod phase_one;

pub mod words;
pub mod hard_sub_detect;
#[cfg(test)]
mod phase_two;

pub mod model_hub;

pub mod speech_timing;
pub(crate) mod local_analysis;

pub mod editorial;
pub mod review_windows;
pub mod joint_qc;
#[cfg(test)]
mod phase_three;

pub mod sound_style;
pub mod dialogue_finish;
pub mod beat_evidence;
pub mod library_tags;
pub mod series;
pub mod templates;
#[cfg(test)]
mod phase_four;
pub mod picture;
pub mod nle_export;
#[cfg(test)]
mod phase_five;
#[cfg(test)]
mod phase_integration;
