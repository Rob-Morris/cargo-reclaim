use std::fmt;
use std::path::PathBuf;

#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse(toml::de::Error),
    UnsupportedVersion(u16),
    InvalidDuration(String),
    InvalidSize(String),
    InvalidPercentage(String),
    InvalidBackgroundMode(String),
    InvalidWholeTargetMode(String),
    InvalidPressureRetention,
    PressureRetentionExceedsKeepWindow,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(
                    formatter,
                    "failed to read config {}: {source}",
                    path.display()
                )
            }
            Self::Parse(error) => write!(formatter, "failed to parse config: {error}"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported config version {version}")
            }
            Self::InvalidPressureRetention => formatter.write_str("disk-pressure retention thresholds must be distinct, with shorter retention at lower free space"),
            Self::PressureRetentionExceedsKeepWindow => formatter.write_str(
                "disk-pressure retention needs [planner].recent_write_keep_window, and no tier may keep longer than it",
            ),
            Self::InvalidDuration(value) => write!(formatter, "invalid config duration `{value}`"),
            Self::InvalidSize(value) => write!(formatter, "invalid config size `{value}`"),
            Self::InvalidPercentage(value) => {
                write!(formatter, "invalid config percentage `{value}`")
            }
            Self::InvalidBackgroundMode(value) => {
                write!(formatter, "invalid background mode `{value}`")
            }
            Self::InvalidWholeTargetMode(value) => {
                write!(formatter, "invalid whole-target mode `{value}`")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<toml::de::Error> for ConfigError {
    fn from(error: toml::de::Error) -> Self {
        Self::Parse(error)
    }
}
