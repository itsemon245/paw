pub mod config;
pub mod hash;
pub mod ipc;
pub mod node;
pub mod plugin;
pub mod redact;
pub mod types;

pub use config::{
    BrainBackendConfig, BrainsConfig, ConfigError, DEFAULT_CONFIG_PATH, DEFAULT_ENV_PATH,
    DiscordChannelConfig, GatewayConfig, MatrixChannelConfig, McpPluginConfig, NodesConfig,
    PawConfig, PluginsConfig, PolicyConfig, TelegramChannelConfig, load_env_file, parse_env_file,
};
pub use hash::canonical_args_hash;
pub use ipc::{DaemonStatus, IpcRequest, IpcResponse, MemoryHitSummary, expand_tilde};
pub use node::{MAX_NODE_FRAME_BYTES, NodeFrame, NodeInfo, NodeNameError, validate_node_name};
pub use plugin::{
    ConflictResolutionRequest, ConflictResolver, NativePlugin, NoopProgressSink, PluginCronSpec,
    PluginError, ProgressSink, SeenItemStore, Tool,
};
pub use redact::Redactor;
pub use types::{
    ApprovalDecision, ApprovalGrant, ApprovalRequest, ApprovalStatus, AuditRecord, Event, Job,
    JobStatus, JobStep, MemoryFact, PluginDescriptor, RiskTier, ToolSpec, TrustLevel,
};
