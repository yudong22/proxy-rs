// The Doubao chat body builder nests a deep `json!` literal (the desktop
// client's `option` block); the default 128 recursion limit is too shallow.
#![recursion_limit = "256"]
pub mod admin;
pub mod admin_auth;
pub mod admin_routes;
pub mod admin_rpc;
pub mod admin_state;
pub mod antigravity;
pub mod api;
pub mod api_token;
pub mod channels;
pub mod claude_config;
pub mod claude_sessions;
pub mod client_accounts;
pub mod client_auth;
pub mod codex_config;
pub mod config;
pub mod console;
pub mod credits;
pub mod desktop_hooks;
pub mod dsh_config;
pub mod env;pub mod error;
pub mod flavor;
pub mod growth;
pub mod growth_runner;
pub mod images;
pub mod launch_agent;
pub mod metrics;
pub mod models;
pub mod pool_transfer;
pub mod providers;
pub mod proxy;
pub mod router;
pub mod scheduler;
pub mod scheduler_state;
pub mod service;
pub mod session;
pub mod session_pool;
pub mod sessions;
pub mod settings;
pub mod stats;
pub mod translate;
pub mod util;
pub mod videos;
pub mod workbuddy_auth;

pub use config::{Config, ModelsFlavor};
pub use error::{ProxyError, ProxyResult};
pub use providers::{builtin_presets, fetch_models, GuiModel, ProviderPreset};
pub use service::ServiceController;
pub use session::{ClientKind, SessionInfo};
pub use settings::{
    data_dir, dotenv_path, log_dir, log_file_path, settings_path, GuiSettings, LogBuffer, LogEntry,
    DEFAULT_PORT,
};
pub use stats::{DayStats, SessionUsageTotal, StatsDb, TokenRecord};
