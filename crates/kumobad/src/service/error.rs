use crate::stderr::Level;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{1}")]
    Status(u16, String),
    #[error("{message}")]
    Coded {
        status: u16,
        code: &'static str,
        message: String,
    },
    #[error("{message}")]
    Reasoned {
        status: u16,
        reason: &'static str,
        message: String,
    },
    #[error(transparent)]
    Sandbox(#[from] kumoba::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl ApiError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Status(status, _)
            | Self::Coded { status, .. }
            | Self::Reasoned { status, .. } => *status,
            Self::Sandbox(kumoba::Error::InvalidInput(_)) => 400,
            Self::Sandbox(
                kumoba::Error::NotRunning
                | kumoba::Error::Busy
                | kumoba::Error::InUse
                | kumoba::Error::CheckpointInUse { .. },
            ) => 409,
            Self::Sandbox(kumoba::Error::Deleted | kumoba::Error::CheckpointNotFound(_)) => 404,
            Self::Sandbox(kumoba::Error::Capacity) => 429,
            Self::Sandbox(kumoba::Error::ExceedsHostMemory { .. } | kumoba::Error::Guest(_)) => 422,
            Self::Sandbox(kumoba::Error::DiskFull { .. }) => 507,
            _ => 500,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Coded { code, .. } => return code,
            Self::Sandbox(kumoba::Error::ExceedsHostMemory { .. }) => {
                return "exceeds_host_memory";
            }
            _ => {}
        }
        match self.status() {
            400 => "invalid_request",
            403 => "forbidden",
            404 => "not_found",
            408 => "request_timeout",
            409 => "conflict",
            413 => "request_too_large",
            422 => "guest_error",
            426 => "upgrade_required",
            429 => "capacity",
            502 => "bad_gateway",
            503 => "unavailable",
            504 => "gateway_timeout",
            507 => "disk_full",
            _ => "internal",
        }
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Reasoned { reason, .. } => Some(reason),
            Self::Sandbox(kumoba::Error::NotRunning) => Some("not_started"),
            Self::Sandbox(kumoba::Error::Busy | kumoba::Error::InUse) => Some("busy"),
            Self::Sandbox(kumoba::Error::CheckpointInUse { .. }) => Some("checkpoint_in_use"),
            Self::Sandbox(kumoba::Error::Deleted) => Some("sandbox_not_found"),
            Self::Sandbox(kumoba::Error::CheckpointNotFound(_)) => Some("checkpoint_not_found"),
            Self::Sandbox(kumoba::Error::OutcomeUnknown(_)) => Some("outcome_unknown"),
            _ => None,
        }
    }

    pub fn sandbox_not_found(id: &str) -> Self {
        Self::Reasoned {
            status: 404,
            reason: "sandbox_not_found",
            message: format!("sandbox {id} not found"),
        }
    }

    pub fn not_started(id: &str) -> Self {
        Self::Reasoned {
            status: 409,
            reason: "not_started",
            message: format!("sandbox {id} is not started"),
        }
    }

    pub fn unknown_image(name: &str, available: &[String]) -> Self {
        let available = if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        };
        Self::Reasoned {
            status: 400,
            reason: "unknown_image",
            message: format!("unknown image {name}; the images here are: {available}"),
        }
    }

    pub fn invalid_cursor() -> Self {
        Self::Reasoned {
            status: 400,
            reason: "invalid_cursor",
            message: "invalid cursor".into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::Status(400, message.into())
    }

    pub fn draining(message: &str) -> Self {
        Self::Coded {
            status: 409,
            code: "draining",
            message: message.into(),
        }
    }

    pub fn not_idle(idle_ms: u64) -> Self {
        Self::Coded {
            status: 409,
            code: "not_idle",
            message: format!(
                "the sandbox has open operations or was active in the last {idle_ms} ms, so it was left running"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Drain {
    #[default]
    Off,
    On {
        strict: bool,
    },
}

impl Drain {
    pub fn is_on(self) -> bool {
        matches!(self, Self::On { .. })
    }

    pub fn is_strict(self) -> bool {
        self == Self::On { strict: true }
    }

    pub(super) fn log(self, source: &str) {
        crate::stderr::event(
            Level::Info,
            "drain",
            serde_json::json!({
                "draining": self.is_on(),
                "strict": self.is_strict(),
                "source": source,
            }),
        );
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub(super) const DRAINING: &str = "kumobad is draining and creates no sandboxes";
