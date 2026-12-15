use std::collections::HashSet;
use std::env;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::external::Provider;

pub const CONFIG_VERSION: u32 = 9;

#[derive(Clone, Debug, Serialize)]
#[serde(default)]
pub struct MusicRootConfig {
    pub id: String,
    pub path: String,
}

impl Default for MusicRootConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            path: String::new(),
        }
    }
}

impl<'de> Deserialize<'de> for MusicRootConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Path(String),
            Full { id: Option<String>, path: String },
        }

        let repr = Repr::deserialize(deserializer)?;
        let (id, path) = match repr {
            Repr::Path(path) => (String::new(), path),
            Repr::Full { id, path } => (id.unwrap_or_default(), path),
        };

        Ok(Self { id, path })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MetadataSourceConfig {
    pub id: String,
    pub provider: Provider,
    pub enabled: bool,
    pub api_key: String,
    pub user_agent: String,
}

impl Default for MetadataSourceConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider: Provider::TheAudioDb,
            enabled: true,
            api_key: String::new(),
            user_agent: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub version: u32,
    pub music_root: String,
    #[serde(default)]
    pub music_roots: Vec<MusicRootConfig>,
    pub index_path: String,
    pub metadata_path: String,
    /// Per-file compressed limit; larger exports become numbered backup parts.
    pub metadata_backup_max_archive_mib: u64,
    /// Aggregate decompressed bound for an entire backup set.
    pub metadata_backup_max_expanded_mib: u64,
    pub metadata_backup_max_manifest_mib: u64,
    #[serde(alias = "log_path")]
    pub log_dir: String,
    pub log_debug_enabled: bool,
    pub port: u16,
    #[serde(default = "default_admin_port")]
    pub admin_port: u16,
    pub admin_bind_addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind_addr: Option<String>,
    pub quic_enabled: bool,
    /// Startup-only opt-in; enable after client/server migration validation.
    pub quic_allow_client_migration: bool,
    pub quic_port: u16,
    pub quic_cert_path: String,
    pub quic_key_path: String,
    pub quic_self_signed: bool,
    pub watch_music: bool,
    pub watch_debounce_secs: u64,
    /// How long a sign-in lasts while [`ServerConfig::sessions_expire`] is on.
    pub session_ttl_secs: u64,
    /// Off: sign-ins last until the user signs out or an administrator revokes them.
    pub sessions_expire: bool,
    pub stats_collection_enabled: bool,
    pub external_metadata_enabled: bool,
    pub external_metadata_sources: Vec<MetadataSourceConfig>,
    #[serde(default, skip_serializing)]
    pub external_metadata_provider: String,
    #[serde(default, skip_serializing)]
    pub external_metadata_api_key: String,
    pub external_metadata_min_interval_secs: u64,
    pub external_metadata_timeout_secs: u64,
    pub external_metadata_enrich_on_scan: bool,
    pub external_metadata_scan_limit: usize,
    pub external_metadata_on_tag_error: bool,
    pub stream_cache_enabled: bool,
    pub stream_cache_dir: String,
    /// Disk budgets for prepared offline downloads, including the file being encoded.
    pub download_cache_max_mib: u64,
    pub download_file_max_mib: u64,
    /// Startup-only memory and workload budgets; restart after changing them.
    pub resources: crate::resources::ResourceLimits,
    /// Whether apps may use VIBE shuffle. Off by default.
    pub vibe_enabled: bool,
    /// Set by the console's index button and cleared by its stop button or by turning VIBE off. While set, each
    /// finished scan and each startup indexes tracks that have no current VIBE vectors.
    pub vibe_indexing: bool,
    /// VIBE indexing processes while nobody is listening and no scan runs; otherwise indexing uses one.
    pub vibe_index_workers: usize,
}

/// The settings the server reads once at startup. A saved change to any of them waits for a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupSettings {
    port: u16,
    admin_port: u16,
    admin_bind_addr: Option<IpAddr>,
    quic_port: u16,
    index_path: String,
    log_dir: String,
}

impl StartupSettings {
    pub fn of(config: &ServerConfig) -> Self {
        Self {
            port: config.port,
            admin_port: config.admin_port,
            admin_bind_addr: parse_admin_bind_addr(&config.admin_bind_addr).ok(),
            quic_port: config.quic_port,
            index_path: config.index_path.trim().to_owned(),
            log_dir: config.log_dir.trim().to_owned(),
        }
    }
}

/// How long a new sign-in lasts under `config`, or `None` for until sign-out.
pub fn session_lifetime(config: &ServerConfig) -> Option<std::time::Duration> {
    let seconds = if config.session_ttl_secs == 0 {
        60 * 60 * 24 * 7
    } else {
        config.session_ttl_secs
    };

    config.sessions_expire.then(|| std::time::Duration::from_secs(seconds))
}

/// The most VIBE indexing processes an administrator can allow.
pub const MAX_VIBE_INDEX_WORKERS: usize = 8;

fn default_admin_port() -> u16 {
    3002
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            music_root: "".to_string(),
            music_roots: Vec::new(),
            index_path: "library.redb".to_string(),
            metadata_path: "metadata".to_string(),
            metadata_backup_max_archive_mib: 16 * 1024,
            metadata_backup_max_expanded_mib: 32 * 1024,
            metadata_backup_max_manifest_mib: 1024,
            log_dir: "logs".to_string(),
            log_debug_enabled: false,
            port: 3000,
            admin_port: default_admin_port(),
            admin_bind_addr: "0.0.0.0".to_string(),
            bind_addr: None,
            quic_enabled: true,
            quic_allow_client_migration: false,
            quic_port: 3001,
            quic_cert_path: "quic_cert.pem".to_string(),
            quic_key_path: "quic_key.pem".to_string(),
            quic_self_signed: true,
            watch_music: true,
            watch_debounce_secs: 2,
            session_ttl_secs: 60 * 60 * 24 * 7,
            sessions_expire: true,
            stats_collection_enabled: false,
            external_metadata_enabled: false,
            external_metadata_sources: Vec::new(),
            external_metadata_provider: "theaudiodb".to_string(),
            external_metadata_api_key: "".to_string(),
            external_metadata_min_interval_secs: 60 * 60 * 24,
            external_metadata_timeout_secs: 8,
            external_metadata_enrich_on_scan: false,
            external_metadata_scan_limit: 50,
            external_metadata_on_tag_error: true,
            stream_cache_enabled: true,
            stream_cache_dir: "stream_cache".to_string(),
            download_cache_max_mib: 1024,
            download_file_max_mib: 256,
            resources: crate::resources::ResourceLimits::default(),
            vibe_enabled: false,
            vibe_indexing: false,
            vibe_index_workers: 2,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("yaml error: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("{0}")]
    InvalidPorts(&'static str),
    #[error("{0}")]
    InvalidAdminBind(&'static str),
    #[error("{0}")]
    InvalidBackupLimits(&'static str),
    #[error("{0}")]
    InvalidResources(&'static str),
    #[error("{0}")]
    InvalidVibe(&'static str),
}

pub fn validate_vibe_index_workers(workers: usize) -> Result<(), &'static str> {
    if (1..=MAX_VIBE_INDEX_WORKERS).contains(&workers) {
        Ok(())
    } else {
        Err("vibe_index_workers must be between 1 and 8")
    }
}

pub fn validate_backup_limits(config: &ServerConfig) -> Result<(), &'static str> {
    for value in [
        config.metadata_backup_max_archive_mib,
        config.metadata_backup_max_expanded_mib,
        config.metadata_backup_max_manifest_mib,
    ] {
        if value == 0 || value.checked_mul(1024 * 1024).is_none() {
            return Err("metadata backup size limits must be positive MiB values without byte-count overflow");
        }
    }

    if config.metadata_backup_max_manifest_mib * 1024 * 1024 > isize::MAX as u64 {
        return Err("metadata backup manifest limit exceeds this platform's addressable allocation size");
    }

    Ok(())
}

pub fn validate_download_limits(config: &ServerConfig) -> Result<(), &'static str> {
    if config.download_file_max_mib == 0
        || config.download_cache_max_mib < config.download_file_max_mib
        || config.download_cache_max_mib.checked_mul(1024 * 1024).is_none()
    {
        return Err("download file limit must be positive and fit within the download cache limit in MiB");
    }

    Ok(())
}

pub fn validate_ports(port: u16, admin_port: u16, quic_port: u16) -> Result<(), &'static str> {
    if port == 0 {
        return Err("port must be between 1 and 65535");
    }

    if admin_port == 0 {
        return Err("admin_port must be between 1 and 65535");
    }

    if quic_port == 0 {
        return Err("quic_port must be between 1 and 65535");
    }

    if quic_port == port {
        return Err("quic_port must be different from port");
    }

    if port == admin_port {
        return Err("port must be different from admin_port");
    }

    if quic_port == admin_port {
        return Err("quic_port must be different from admin_port");
    }

    Ok(())
}

pub fn parse_admin_bind_addr(value: &str) -> Result<IpAddr, &'static str> {
    let ip = value
        .trim()
        .parse::<IpAddr>()
        .map_err(|_| "admin_bind_addr must be a valid IPv4 or IPv6 address")?;
    if ip.is_multicast() || ip == IpAddr::V4(std::net::Ipv4Addr::BROADCAST) {
        return Err("admin_bind_addr must be a local interface or wildcard IP address");
    }

    Ok(ip)
}

pub fn config_path_from_env() -> PathBuf {
    match env::var("PHONOLITE_CONFIG") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => default_config_path(),
    }
}

fn default_config_path() -> PathBuf {
    match env::current_exe() {
        Ok(exe) => exe
            .parent()
            .map(|dir| dir.join("config.yaml"))
            .unwrap_or_else(|| PathBuf::from("config.yaml")),
        Err(_) => PathBuf::from("config.yaml"),
    }
}

pub fn load_or_create_config(path: &Path) -> Result<(ServerConfig, bool), ConfigError> {
    if path.exists() {
        let contents = fs::read_to_string(path)?;
        let mut config: ServerConfig = serde_yaml::from_str(&contents)?;
        let legacy_bind_addr = config.bind_addr.clone();
        if config.external_metadata_sources.is_empty() {
            let provider = config.external_metadata_provider.trim();
            let api_key = config.external_metadata_api_key.trim();
            if !api_key.is_empty() && provider.eq_ignore_ascii_case("theaudiodb") {
                config.external_metadata_sources.push(MetadataSourceConfig {
                    id: format!("src-{}", source_id_suffix()),
                    provider: Provider::TheAudioDb,
                    enabled: config.external_metadata_enabled,
                    api_key: api_key.to_string(),
                    user_agent: String::new(),
                });
            }
        }

        let prev_version = config.version;
        if config.version < CONFIG_VERSION {
            config.version = CONFIG_VERSION;
        }

        if config.metadata_path.trim().is_empty() {
            config.metadata_path = "metadata".to_string();
        }

        if config.log_dir.trim().is_empty() {
            config.log_dir = "logs".to_string();
        }

        if config.stream_cache_dir.trim().is_empty() {
            config.stream_cache_dir = "stream_cache".to_string();
        }

        // A hand-edited value outside the range would otherwise make every later save fail.
        config.vibe_index_workers = config.vibe_index_workers.clamp(1, MAX_VIBE_INDEX_WORKERS);

        if prev_version < 7 {
            config.log_debug_enabled = false;
        }

        if prev_version < 8 && config.log_dir.trim().is_empty() {
            config.log_dir = "logs".to_string();
        }

        if config.port == 0 {
            if let Some(bind_addr) = legacy_bind_addr.as_deref() {
                if let Some(port) = parse_port(bind_addr) {
                    config.port = port;
                }
            }

            if config.port == 0 {
                config.port = 3000;
            }
        }

        if prev_version < 5 {
            config.quic_enabled = true;
            config.quic_self_signed = true;
        }

        if config.quic_port == 0 {
            config.quic_port = config.port.saturating_add(1);
        }

        if config.quic_cert_path.trim().is_empty() {
            config.quic_cert_path = "quic_cert.pem".to_string();
        }

        if config.quic_key_path.trim().is_empty() {
            config.quic_key_path = "quic_key.pem".to_string();
        }

        normalize_music_roots(&mut config);
        config.bind_addr = normalize_bind_addr(legacy_bind_addr);
        validate_ports(config.port, config.admin_port, config.quic_port).map_err(ConfigError::InvalidPorts)?;
        validate_backup_limits(&config).map_err(ConfigError::InvalidBackupLimits)?;
        validate_download_limits(&config).map_err(ConfigError::InvalidResources)?;
        config.resources.validate().map_err(ConfigError::InvalidResources)?;
        config.admin_bind_addr = parse_admin_bind_addr(&config.admin_bind_addr)
            .map_err(ConfigError::InvalidAdminBind)?
            .to_string();
        return Ok((config, false));
    }

    let config = ServerConfig::default();
    save_config(path, &config)?;

    Ok((config, true))
}

pub fn save_config(path: &Path, config: &ServerConfig) -> Result<(), ConfigError> {
    config.resources.validate().map_err(ConfigError::InvalidResources)?;
    validate_backup_limits(config).map_err(ConfigError::InvalidBackupLimits)?;
    validate_download_limits(config).map_err(ConfigError::InvalidResources)?;
    validate_ports(config.port, config.admin_port, config.quic_port).map_err(ConfigError::InvalidPorts)?;
    parse_admin_bind_addr(&config.admin_bind_addr).map_err(ConfigError::InvalidAdminBind)?;
    validate_vibe_index_workers(config.vibe_index_workers).map_err(ConfigError::InvalidVibe)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let contents = serde_yaml::to_string(config)?;
    fs::write(path, contents)?;

    Ok(())
}

pub(crate) fn normalize_music_roots(config: &mut ServerConfig) {
    let legacy = config.music_root.trim().to_string();
    let mut roots = Vec::new();
    for root in std::mem::take(&mut config.music_roots) {
        let path = root.path.trim();
        if path.is_empty() {
            continue;
        }

        roots.push(MusicRootConfig {
            id: root.id.trim().to_string(),
            path: path.to_string(),
        });
    }

    if roots.is_empty() && !legacy.is_empty() {
        roots.push(MusicRootConfig {
            id: String::new(),
            path: legacy.clone(),
        });
    }

    let mut seen = HashSet::new();
    let mut default_used = false;
    for root in roots.iter_mut() {
        let id = root.id.trim().to_string();
        if id.is_empty() {
            if default_used {
                root.id = new_music_root_id();
            } else {
                root.id.clear();
                default_used = true;
            }
        } else if seen.contains(&id) {
            root.id = new_music_root_id();
        } else {
            root.id = id;
        }

        if !root.id.is_empty() {
            seen.insert(root.id.clone());
        }
    }

    config.music_roots = roots;
    config.music_root = config
        .music_roots
        .iter()
        .find(|root| root.id.is_empty())
        .or_else(|| config.music_roots.first())
        .map(|root| root.path.clone())
        .unwrap_or_default();
}

pub(crate) fn new_music_root_id() -> String {
    format!("root-{}", source_id_suffix())
}

pub fn resolve_path(config_path: &Path, value: &str) -> PathBuf {
    let raw = PathBuf::from(value);
    if raw.is_absolute() {
        return raw;
    }

    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base.join(raw)
}

pub fn resolve_music_roots(config_path: &Path, roots: &[MusicRootConfig]) -> Vec<library::LibraryRoot> {
    let mut out = Vec::new();
    for root in roots {
        let trimmed = root.path.trim();
        if trimmed.is_empty() {
            continue;
        }

        let resolved = resolve_path(config_path, trimmed);
        out.push(library::LibraryRoot::new(root.id.clone(), resolved));
    }

    out
}

pub fn resolve_music_root(config_path: &Path, value: &str) -> Option<PathBuf> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(resolve_path(config_path, trimmed))
    }
}

fn parse_port(value: &str) -> Option<u16> {
    split_bind_addr(value).1
}

fn source_id_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}

pub fn bind_target(bind_addr: Option<&str>, port: u16) -> String {
    let host = bind_addr.and_then(normalize_bind_addr_str).unwrap_or_else(|| "0.0.0.0".to_string());
    format_bind_target(&host, port)
}

fn normalize_bind_addr(value: Option<String>) -> Option<String> {
    value.and_then(|value| normalize_bind_addr_str(&value))
}

fn normalize_bind_addr_str(value: &str) -> Option<String> {
    split_bind_addr(value).0
}

fn split_bind_addr(value: &str) -> (Option<String>, Option<u16>) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return (None, None);
    }

    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return (Some(addr.ip().to_string()), Some(addr.port()));
    }

    if let Some(host) = trimmed.strip_prefix('[').and_then(|value| value.strip_suffix(']')).map(str::trim) {
        if host.is_empty() {
            return (None, None);
        }

        return (Some(host.to_string()), None);
    }

    if trimmed.matches(':').count() > 1 {
        return (Some(trimmed.to_string()), None);
    }

    if let Some((host, port)) = trimmed.rsplit_once(':') {
        if let Ok(port) = port.trim().parse::<u16>() {
            let host = host.trim();
            if host.is_empty() {
                return (None, Some(port));
            }

            return (Some(host.to_string()), Some(port));
        }
    }

    (Some(trimmed.to_string()), None)
}

fn format_bind_target(host: &str, port: u16) -> String {
    if host.starts_with('[') && host.ends_with(']') {
        format!("{}:{}", host, port)
    } else if host.contains(':') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bind_target, load_or_create_config, normalize_music_roots, parse_port, save_config, session_lifetime, split_bind_addr, validate_ports,
        ConfigError, MusicRootConfig, ServerConfig, StartupSettings,
    };

    #[test]
    fn only_settings_read_at_startup_wait_for_a_restart() {
        let started = ServerConfig::default();
        let startup = StartupSettings::of(&started);
        let live = ServerConfig {
            watch_music: !started.watch_music,
            session_ttl_secs: 60,
            sessions_expire: false,
            metadata_path: "elsewhere".into(),
            vibe_index_workers: 3,
            index_path: format!(" {} ", started.index_path),
            ..started.clone()
        };
        assert_eq!(StartupSettings::of(&live), startup);
        for changed in [
            ServerConfig {
                port: started.port + 1,
                ..started.clone()
            },
            ServerConfig {
                quic_port: started.quic_port + 1,
                ..started.clone()
            },
            ServerConfig {
                admin_port: started.admin_port + 1,
                ..started.clone()
            },
            ServerConfig {
                admin_bind_addr: "127.0.0.1".into(),
                ..started.clone()
            },
            ServerConfig {
                index_path: "other-index".into(),
                ..started.clone()
            },
            ServerConfig {
                log_dir: "other-logs".into(),
                ..started.clone()
            },
        ] {
            assert_ne!(StartupSettings::of(&changed), startup);
        }
    }

    #[test]
    fn sign_ins_last_the_saved_length_or_until_sign_out() {
        let config = ServerConfig::default();
        assert_eq!(session_lifetime(&config), Some(std::time::Duration::from_secs(7 * 24 * 60 * 60)));
        assert_eq!(
            session_lifetime(&ServerConfig {
                sessions_expire: false,
                ..config.clone()
            }),
            None
        );
        assert_eq!(
            session_lifetime(&ServerConfig {
                session_ttl_secs: 0,
                ..config.clone()
            }),
            session_lifetime(&config)
        );
        let legacy: ServerConfig = serde_yaml::from_str("session_ttl_secs: 3600\n").unwrap();
        assert!(legacy.sessions_expire, "configs saved before the switch keep expiring");
    }

    #[test]
    fn client_migration_requires_an_explicit_configuration_opt_in() {
        let legacy: ServerConfig = serde_yaml::from_str("quic_enabled: true\n").unwrap();
        assert!(!legacy.quic_allow_client_migration);
        let enabled: ServerConfig = serde_yaml::from_str("quic_allow_client_migration: true\n").unwrap();
        assert!(enabled.quic_allow_client_migration);
        let round_trip: ServerConfig = serde_yaml::from_str(&serde_yaml::to_string(&enabled).unwrap()).unwrap();
        assert!(round_trip.quic_allow_client_migration);
    }

    struct TemporaryConfig(std::path::PathBuf);

    impl TemporaryConfig {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("phonolite-config-test-{}.yaml", uuid::Uuid::new_v4())))
        }
    }

    impl Drop for TemporaryConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn download_limits_default_safely_and_reject_invalid_or_overflowing_budgets() {
        let mut config: ServerConfig = serde_yaml::from_str("music_root: ''\n").unwrap();
        assert_eq!(config.download_cache_max_mib, 1024);
        assert_eq!(config.download_file_max_mib, 256);
        assert!(super::validate_download_limits(&config).is_ok());
        config.download_file_max_mib = 0;
        assert!(super::validate_download_limits(&config).is_err());
        config.download_file_max_mib = 2048;
        assert!(super::validate_download_limits(&config).is_err());
        config.download_cache_max_mib = u64::MAX;
        assert!(super::validate_download_limits(&config).is_err());
    }

    #[test]
    fn metadata_backup_limits_default_and_roundtrip_without_changing_legacy_configs() {
        let legacy: ServerConfig = serde_yaml::from_str("music_root: ''\n").unwrap();
        assert_eq!(legacy.metadata_backup_max_archive_mib, 16 * 1024);
        assert_eq!(legacy.metadata_backup_max_expanded_mib, 32 * 1024);
        assert_eq!(legacy.metadata_backup_max_manifest_mib, 1024);
        let file = TemporaryConfig::new();
        let config = ServerConfig {
            metadata_backup_max_archive_mib: 64 * 1024,
            metadata_backup_max_expanded_mib: 128 * 1024,
            metadata_backup_max_manifest_mib: 2048,
            ..legacy
        };
        save_config(&file.0, &config).unwrap();
        let loaded = load_or_create_config(&file.0).unwrap().0;
        assert_eq!(loaded.metadata_backup_max_archive_mib, 64 * 1024);
        assert_eq!(loaded.metadata_backup_max_expanded_mib, 128 * 1024);
        assert_eq!(loaded.metadata_backup_max_manifest_mib, 2048);
        for manifest in [0, u64::MAX] {
            let invalid = ServerConfig {
                metadata_backup_max_manifest_mib: manifest,
                ..ServerConfig::default()
            };
            assert!(matches!(save_config(&file.0, &invalid), Err(ConfigError::InvalidBackupLimits(_))));
        }

        for (archive, expanded) in [(0, 1), (1, 0), (u64::MAX, 1), (1, u64::MAX)] {
            let invalid = ServerConfig {
                metadata_backup_max_archive_mib: archive,
                metadata_backup_max_expanded_mib: expanded,
                ..ServerConfig::default()
            };
            assert!(matches!(save_config(&file.0, &invalid), Err(ConfigError::InvalidBackupLimits(_))));
            std::fs::write(&file.0, serde_yaml::to_string(&invalid).unwrap()).unwrap();
            assert!(matches!(load_or_create_config(&file.0), Err(ConfigError::InvalidBackupLimits(_))));
        }
    }

    #[test]
    fn duplicate_ports_are_rejected_on_load_and_save_even_when_quic_is_disabled() {
        let file = TemporaryConfig::new();
        let valid = serde_yaml::to_string(&ServerConfig::default()).unwrap();
        for quic_enabled in [true, false] {
            for (port, admin_port, quic_port, message) in [
                (3000, 3000, 3001, "port must be different from admin_port"),
                (3000, 3002, 3000, "quic_port must be different from port"),
                (3000, 3001, 3001, "quic_port must be different from admin_port"),
                (3000, 3000, 3000, "quic_port must be different from port"),
            ] {
                let config = ServerConfig {
                    port,
                    admin_port,
                    quic_port,
                    quic_enabled,
                    ..ServerConfig::default()
                };
                let invalid = serde_yaml::to_string(&config).unwrap();
                std::fs::write(&file.0, &invalid).unwrap();
                let error = load_or_create_config(&file.0).unwrap_err();
                assert!(matches!(error, ConfigError::InvalidPorts(_)));
                assert_eq!(error.to_string(), message);
                assert_eq!(std::fs::read_to_string(&file.0).unwrap(), invalid);

                std::fs::write(&file.0, &valid).unwrap();
                let error = save_config(&file.0, &config).unwrap_err();
                assert!(matches!(error, ConfigError::InvalidPorts(_)));
                assert_eq!(error.to_string(), message);
                assert_eq!(
                    std::fs::read_to_string(&file.0).unwrap(),
                    valid,
                    "invalid settings must not overwrite the saved configuration"
                );
            }
        }
    }

    #[test]
    fn distinct_ports_are_persisted_without_reassignment() {
        let file = TemporaryConfig::new();
        let config = ServerConfig {
            port: 1,
            admin_port: u16::MAX,
            quic_port: 3000,
            ..ServerConfig::default()
        };
        save_config(&file.0, &config).unwrap();
        let (loaded, created) = load_or_create_config(&file.0).unwrap();
        assert!(!created);
        assert_eq!((loaded.port, loaded.admin_port, loaded.quic_port), (1, u16::MAX, 3000));
    }

    #[test]
    fn admin_bind_addresses_are_validated_on_load_and_save() {
        let file = TemporaryConfig::new();
        let valid = serde_yaml::to_string(&ServerConfig::default()).unwrap();
        for address in ["127.0.0.1", "192.168.1.10", " 0.0.0.0 ", "::1", "::", "fd00::10"] {
            let config = ServerConfig {
                admin_bind_addr: address.into(),
                ..ServerConfig::default()
            };
            save_config(&file.0, &config).unwrap();
            let (loaded, _) = load_or_create_config(&file.0).unwrap();
            assert_eq!(loaded.admin_bind_addr, address.trim());
        }

        for address in [
            "",
            "example.invalid",
            "192.168.1.10:3002",
            "[::1]:3002",
            "999.0.0.1",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
        ] {
            let config = ServerConfig {
                admin_bind_addr: address.into(),
                ..ServerConfig::default()
            };
            std::fs::write(&file.0, serde_yaml::to_string(&config).unwrap()).unwrap();
            assert!(
                matches!(load_or_create_config(&file.0), Err(ConfigError::InvalidAdminBind(_))),
                "{address}"
            );
            std::fs::write(&file.0, &valid).unwrap();
            assert!(
                matches!(save_config(&file.0, &config), Err(ConfigError::InvalidAdminBind(_))),
                "{address}"
            );
            assert_eq!(std::fs::read_to_string(&file.0).unwrap(), valid);
        }
    }

    #[test]
    fn no_port_can_be_zero() {
        for (port, admin_port, quic_port) in [(0, 3002, 3001), (3000, 0, 3001), (3000, 3002, 0)] {
            assert!(validate_ports(port, admin_port, quic_port).is_err());
        }
    }

    #[test]
    fn parse_legacy_ipv4_bind_addr() {
        assert_eq!(parse_port("127.0.0.1:9000"), Some(9000));
        assert_eq!(split_bind_addr("127.0.0.1:9000").0.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn parse_legacy_ipv6_bind_addr() {
        assert_eq!(parse_port("[::1]:9000"), Some(9000));
        assert_eq!(split_bind_addr("[::1]:9000").0.as_deref(), Some("::1"));
    }

    #[test]
    fn format_ipv6_bind_target() {
        assert_eq!(bind_target(Some("::"), 3000), "[::]:3000");
    }

    #[test]
    fn bind_target_defaults_to_all_interfaces() {
        assert_eq!(bind_target(None, 3000), "0.0.0.0:3000");
    }

    #[test]
    fn normalize_music_roots_migrates_legacy_root_when_list_is_empty() {
        let mut config = ServerConfig {
            music_root: "D:/music".to_string(),
            music_roots: Vec::new(),
            ..ServerConfig::default()
        };

        normalize_music_roots(&mut config);

        assert_eq!(config.music_roots.len(), 1);
        assert_eq!(config.music_roots[0].id, "");
        assert_eq!(config.music_roots[0].path, "D:/music");
        assert_eq!(config.music_root, "D:/music");
    }

    #[test]
    fn normalize_music_roots_assigns_unique_ids_after_the_default_root() {
        let mut config = ServerConfig {
            music_roots: vec![
                MusicRootConfig {
                    id: "".to_string(),
                    path: "D:/music".to_string(),
                },
                MusicRootConfig {
                    id: "".to_string(),
                    path: "E:/music".to_string(),
                },
                MusicRootConfig {
                    id: "dup".to_string(),
                    path: "F:/music".to_string(),
                },
                MusicRootConfig {
                    id: "dup".to_string(),
                    path: "G:/music".to_string(),
                },
            ],
            ..ServerConfig::default()
        };

        normalize_music_roots(&mut config);

        assert_eq!(config.music_roots[0].id, "");
        assert!(!config.music_roots[1].id.is_empty());
        assert_eq!(config.music_roots[2].id, "dup");
        assert_ne!(config.music_roots[3].id, "dup");
        assert_eq!(config.music_root, "D:/music");
    }
}
