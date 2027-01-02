use crate::model::{
    ClickRequest, CreateCheckpointRequest, CreateRequest, DeleteSecretsRequest, DesktopRequest,
    DragRequest, ExecRequest, ForkRequest, HoverRequest, KeyRequest, PreviewRequest, ResetRequest,
    RunRequest, ScrollRequest, SecretsRequest, ShellRequest, TypeRequest, UpdateRequest,
};
use hyper::Method;
use schemars::{JsonSchema, generate::SchemaSettings};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Commands,
    Images,
    Capacity,
    PruneStopped,
    Info,
    Drain,
    Undrain,
    AccessLog,
    Events,
    Create,
    List,
    Get,
    Update,
    Delete,
    Start,
    Stop,
    Pause,
    Resume,
    Hibernate,
    Fork,
    Reset,
    CreateCheckpoint,
    ListCheckpoints,
    GetCheckpoint,
    DeleteCheckpoint,
    ExportCheckpoint,
    ImportCheckpoint,
    SetSecrets,
    DeleteSecrets,
    Expose,
    PortProxy,
    Dashboard,
    Desktop,
    Exec,
    Shell,
    Run,
    Export,
    Import,
    ReadFile,
    WriteFile,
    ListFiles,
    Screenshot,
    Action,
    Actions,
    Click,
    Hover,
    Drag,
    Scroll,
    Type,
    Key,
    UiTree,
    BrowserTabs,
    BrowserOpen,
    BrowserActivate,
    BrowserClose,
    BrowserNavigate,
    BrowserSnapshot,
    BrowserClick,
    BrowserType,
}

#[derive(Debug, Clone, Copy)]
pub enum Kind {
    String,
    Integer,
    Boolean,
    LabelFilters,
}

pub struct Param {
    pub name: &'static str,
    pub kind: Kind,
    pub required: bool,
    pub description: &'static str,
}

#[derive(Clone, Copy)]
pub enum Input {
    None,
    Json(fn() -> Value),
    Bytes,
}

#[derive(Debug, Clone, Copy)]
pub enum Output {
    Json,
    Events,
    Bytes,
    Terminal,
}

pub struct Spec {
    pub operation: Operation,
    pub name: &'static str,
    pub summary: &'static str,
    pub method: Method,
    pub path: &'static str,
    pub query: &'static [Param],
    pub input: Input,
    pub output: Output,
    pub rest: Option<&'static str>,
    pub cli: Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Render {
    Json,
    Image,
    Elements,
}

pub struct Cli {
    pub positional: &'static [&'static str],
    pub render: Render,
    pub default_sandbox: bool,
    pub mcp: bool,
}

const PLAIN: Cli = Cli {
    positional: &[],
    render: Render::Json,
    default_sandbox: false,
    mcp: true,
};

const NOT_A_TOOL: Cli = Cli {
    mcp: false,
    ..PLAIN
};

const fn defaulted(positional: &'static [&'static str]) -> Cli {
    Cli {
        positional,
        render: Render::Json,
        default_sandbox: true,
        mcp: true,
    }
}

pub const BYTES_FIELD: &str = "content";

const fn param(name: &'static str, kind: Kind, description: &'static str) -> Param {
    Param {
        name,
        kind,
        required: false,
        description,
    }
}

const fn required(name: &'static str, kind: Kind, description: &'static str) -> Param {
    Param {
        name,
        kind,
        required: true,
        description,
    }
}

const GUEST_FILE: &[Param] = &[
    required("path", Kind::String, "Absolute path inside the guest"),
    param("user", Kind::String, "Guest user to act as"),
];

fn body<T: JsonSchema>() -> Value {
    let generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    serde_json::to_value(generator.into_root_schema_for::<T>()).expect("schema serializes")
}

pub static SPECS: &[Spec] = &[
    Spec {
        operation: Operation::Commands,
        name: "commands",
        summary: "Describe every command this daemon serves",
        method: Method::GET,
        path: "/v1/commands",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::Images,
        name: "images",
        summary: "List the images sandboxes can boot",
        method: Method::GET,
        path: "/v1/images",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Capacity,
        name: "capacity",
        summary: "Show how many running slots are in use and the limit",
        method: Method::GET,
        path: "/v1/capacity",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Info,
        name: "info",
        summary: "Show this host's id, versions, images, platform, limits and labels",
        method: Method::GET,
        path: "/v1/info",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Drain,
        name: "drain",
        summary: "Stop creating sandboxes on this host; running ones are untouched",
        method: Method::POST,
        path: "/v1/drain",
        query: &[param(
            "strict",
            Kind::Boolean,
            "Also refuse to start stopped sandboxes",
        )],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Undrain,
        name: "undrain",
        summary: "Create sandboxes on this host again",
        method: Method::DELETE,
        path: "/v1/drain",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Run,
        name: "run",
        summary: "Run one command in a fresh sandbox and delete it afterwards",
        method: Method::POST,
        path: "/v1/run",
        query: &[],
        input: Input::Json(body::<RunRequest>),
        output: Output::Events,
        rest: Some("argv"),
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Create,
        name: "create",
        summary: "Create a sandbox; it stays stopped unless start is set",
        method: Method::POST,
        path: "/v1/sandboxes",
        query: &[],
        input: Input::Json(body::<CreateRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::List,
        name: "list",
        summary: "List sandboxes, newest first",
        method: Method::GET,
        path: "/v1/sandboxes",
        query: &[
            param(
                "label",
                Kind::LabelFilters,
                "Only sandboxes with this label, written key:value (not key=value); repeat to require several",
            ),
            param("limit", Kind::Integer, "Maximum sandboxes to return"),
            param(
                "idle",
                Kind::Boolean,
                "Only started sandboxes with no open operations, the test auto-stop uses",
            ),
            param(
                "idleForMs",
                Kind::Integer,
                "With idle, only those with no activity for at least this many milliseconds (default 0)",
            ),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::PruneStopped,
        name: "prune-stopped",
        summary: "Delete stopped sandboxes and their disks, oldest first, to free disk space",
        method: Method::POST,
        path: "/v1/sandboxes/prune-stopped",
        query: &[
            required(
                "olderThanMs",
                Kind::Integer,
                "Only sandboxes stopped (or, if never started, created) at least this many milliseconds ago; 0 takes every stopped sandbox",
            ),
            param(
                "dryRun",
                Kind::Boolean,
                "List what would be deleted and the bytes it holds, deleting nothing",
            ),
            param(
                "host",
                Kind::String,
                "Under kumobad fleet, prune only this host; without it the fleet prunes every host. A single kumobad refuses any host but its own",
            ),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Get,
        name: "get",
        summary: "Show one sandbox",
        method: Method::GET,
        path: "/v1/sandboxes/{id}",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::Update,
        name: "update",
        summary: "Change a sandbox's labels, timers or network policy",
        method: Method::PATCH,
        path: "/v1/sandboxes/{id}",
        query: &[],
        input: Input::Json(body::<UpdateRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Delete,
        name: "delete",
        summary: "Delete a sandbox and its disk",
        method: Method::DELETE,
        path: "/v1/sandboxes/{id}",
        query: &[
            param(
                "ifStoppedAtMs",
                Kind::Integer,
                "Delete only if the sandbox is still stopped with this stoppedAtMs (0 for one never started); otherwise answer 409 and keep it",
            ),
            param(
                "ifRevision",
                Kind::String,
                "Also require this disk move revision. Requires ifStoppedAtMs",
            ),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Start,
        name: "start",
        summary: "Boot a stopped sandbox",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/start",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Stop,
        name: "stop",
        summary: "Shut a sandbox down, keeping its disk",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/stop",
        query: &[param(
            "ifIdleForMs",
            Kind::Integer,
            "Stop only if the sandbox has no open operations and no activity for at least this many milliseconds, checked when the stop takes the sandbox; otherwise answer 409 not_idle and leave it running",
        )],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Pause,
        name: "pause",
        summary: "Freeze a started sandbox's vCPUs, keeping its memory in RAM; exec and other calls resume it",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/pause",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Resume,
        name: "resume",
        summary: "Resume a paused sandbox, or restore a hibernated one with its processes and memory",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/resume",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Hibernate,
        name: "hibernate",
        summary: "Save a started sandbox's memory next to its disk and stop it; the next command, resume or start restores it",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/hibernate",
        query: &[param(
            "ifIdleForMs",
            Kind::Integer,
            "Hibernate only with no open operations and at least this many idle milliseconds, or answer 409 not_idle",
        )],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Fork,
        name: "fork",
        summary: "Copy a started sandbox, memory and disk, into new started sandboxes that carry on from the same moment",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/fork",
        query: &[],
        input: Input::Json(body::<ForkRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Reset,
        name: "reset",
        summary: "Reset a sandbox in place from a checkpoint or its base image while keeping its id, slot, network, routes and secrets",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/reset",
        query: &[],
        input: Input::Json(body::<ResetRequest>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::CreateCheckpoint,
        name: "checkpoint-create",
        summary: "Capture an immutable reusable checkpoint (memory + CoW disk) from a running or hibernated sandbox",
        method: Method::POST,
        path: "/v1/checkpoints",
        query: &[],
        input: Input::Json(body::<CreateCheckpointRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::ListCheckpoints,
        name: "checkpoint-list",
        summary: "List reusable checkpoints, newest first",
        method: Method::GET,
        path: "/v1/checkpoints",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::ImportCheckpoint,
        name: "checkpoint-import",
        summary: "Import a checkpoint archive exported from another host",
        method: Method::POST,
        path: "/v1/checkpoints/import",
        query: &[param(
            "host",
            Kind::String,
            "Under kumobad fleet, the host to import the checkpoint onto; a single kumobad refuses any host but its own",
        )],
        input: Input::Bytes,
        output: Output::Json,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::GetCheckpoint,
        name: "checkpoint-get",
        summary: "Show one checkpoint by id or name",
        method: Method::GET,
        path: "/v1/checkpoints/{id}",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::DeleteCheckpoint,
        name: "checkpoint-delete",
        summary: "Delete an unused checkpoint by id or name",
        method: Method::DELETE,
        path: "/v1/checkpoints/{id}",
        query: &[param(
            "host",
            Kind::String,
            "Under kumobad fleet, delete only on this host; without it the fleet deletes on every host carrying the checkpoint",
        )],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::ExportCheckpoint,
        name: "checkpoint-export",
        summary: "Stream a checkpoint archive that checkpoint-import recreates on another host",
        method: Method::GET,
        path: "/v1/checkpoints/{id}/export",
        query: &[param(
            "host",
            Kind::String,
            "Under kumobad fleet, export from this host; without it the fleet picks a healthy host carrying the checkpoint",
        )],
        input: Input::None,
        output: Output::Bytes,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::Exec,
        name: "exec",
        summary: "Run a command in a started sandbox and stream its output",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/exec",
        query: &[],
        input: Input::Json(body::<ExecRequest>),
        output: Output::Events,
        rest: Some("argv"),
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::Shell,
        name: "shell",
        summary: "Open an interactive shell in a started sandbox",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/shell",
        query: &[],
        input: Input::Json(body::<ShellRequest>),
        output: Output::Terminal,
        rest: Some("argv"),
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::Export,
        name: "export",
        summary: "Write a stopped sandbox to an archive that import recreates it from, on this host or another",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/export",
        query: &[],
        input: Input::None,
        output: Output::Bytes,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::Import,
        name: "import",
        summary: "Create a stopped sandbox from an archive that export wrote, with its disk, labels and settings",
        method: Method::POST,
        path: "/v1/sandboxes/import",
        query: &[
            param(
                "host",
                Kind::String,
                "Under kumobad fleet, the host to create it on; a single kumobad accepts and ignores it",
            ),
            param(
                "movedFrom",
                Kind::String,
                "A key the new sandbox keeps as movedFrom, so a move whose reply was lost can find its copy",
            ),
        ],
        input: Input::Bytes,
        output: Output::Json,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::ReadFile,
        name: "read-file",
        summary: "Read a file from the guest",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/files",
        query: GUEST_FILE,
        input: Input::None,
        output: Output::Bytes,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::WriteFile,
        name: "write-file",
        summary: "Write a file into the guest, creating missing parent directories",
        method: Method::PUT,
        path: "/v1/sandboxes/{id}/files",
        query: GUEST_FILE,
        input: Input::Bytes,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::ListFiles,
        name: "list-files",
        summary: "List a directory in the guest",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/files/list",
        query: GUEST_FILE,
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::Expose,
        name: "expose",
        summary: "Create a signed, expiring link to a port inside the sandbox",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/preview",
        query: &[],
        input: Input::Json(body::<PreviewRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::PortProxy,
        name: "port-proxy",
        summary: "Proxy HTTP/1.1 or WebSocket traffic to a TCP port inside the sandbox using header authentication",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/ports/{port}/proxy",
        query: &[],
        input: Input::None,
        output: Output::Bytes,
        rest: None,
        cli: NOT_A_TOOL,
    },
    Spec {
        operation: Operation::Dashboard,
        name: "dashboard",
        summary: "Watch active desktops on this daemon in one grid, with optional control (--open to launch)",
        method: Method::POST,
        path: "/v1/dashboard",
        query: &[],
        input: Input::Json(body::<crate::model::DashboardRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Desktop,
        name: "desktop",
        summary: "Start the desktop and return a link to its live view",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop",
        query: &[],
        input: Input::Json(body::<DesktopRequest>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::Screenshot,
        name: "screenshot",
        summary: "Capture the desktop as a PNG or JPEG; settle waits for the screen to stop changing",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/desktop/screenshot",
        query: &[
            param(
                "settle",
                Kind::Boolean,
                "Wait up to 3 seconds for two captures 300 ms apart to match, then return the last one",
            ),
            param(
                "format",
                Kind::String,
                "png (the default, lossless) or jpeg (much smaller for large or busy screens)",
            ),
            param(
                "quality",
                Kind::Integer,
                "JPEG quality from 1 to 100, 80 by default; only with format jpeg",
            ),
            param("user", Kind::String, crate::model::DESKTOP_USER),
        ],
        input: Input::None,
        output: Output::Bytes,
        rest: None,
        cli: Cli {
            render: Render::Image,
            ..defaulted(&[])
        },
    },
    Spec {
        operation: Operation::Action,
        name: "action",
        summary: "Run one desktop action given as a JSON object with a kind",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/action",
        query: &[],
        input: Input::Json(body::<crate::desktop::ActionRequest>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["action"]),
    },
    Spec {
        operation: Operation::Actions,
        name: "actions",
        summary: "Run 1 to 32 desktop actions in order as a JSON array, stopping on error",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/actions",
        query: &[],
        input: Input::Json(body::<crate::desktop::ActionsRequest>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["actions"]),
    },
    Spec {
        operation: Operation::Click,
        name: "click",
        summary: "Click at a point on the desktop; button and double pick other clicks",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/click",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<ClickRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["x", "y"]),
    },
    Spec {
        operation: Operation::Hover,
        name: "hover",
        summary: "Move the pointer to a point on the desktop without clicking",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/hover",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<HoverRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["x", "y"]),
    },
    Spec {
        operation: Operation::Drag,
        name: "drag",
        summary: "Press a mouse button at one point, move to another and release it",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/drag",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<DragRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["fromX", "fromY", "toX", "toY"]),
    },
    Spec {
        operation: Operation::Scroll,
        name: "scroll",
        summary: "Scroll the mouse wheel up or down at a point on the desktop",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/scroll",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<ScrollRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["x", "y", "direction"]),
    },
    Spec {
        operation: Operation::Type,
        name: "type",
        summary: "Type text at the focused field of the desktop",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/type",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<TypeRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["text"]),
    },
    Spec {
        operation: Operation::Key,
        name: "key",
        summary: "Press a key or combination on the desktop, such as Return or ctrl+l",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/desktop/key",
        query: &[],
        input: Input::Json(body::<crate::desktop::Guarded<KeyRequest>>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["key"]),
    },
    Spec {
        operation: Operation::UiTree,
        name: "ui-tree",
        summary: "List the desktop's visible named UI elements with the point to click each one",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/desktop/ui-tree",
        query: &[
            param(
                "limit",
                Kind::Integer,
                "Maximum elements to return, 1 to 2000 (default 200)",
            ),
            param(
                "maxDepth",
                Kind::Integer,
                "How deep to walk the accessibility tree, 1 to 64 (default 30)",
            ),
            param("user", Kind::String, crate::model::DESKTOP_USER),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: Cli {
            render: Render::Elements,
            ..defaulted(&[])
        },
    },
    Spec {
        operation: Operation::BrowserTabs,
        name: "browser-tabs",
        summary: "List Chromium page tabs",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/browser/tabs",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::BrowserOpen,
        name: "browser-open",
        summary: "Open a URL in a new Chromium tab",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/browser/tabs",
        query: &[],
        input: Input::Json(body::<crate::browser::Open>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["url"]),
    },
    Spec {
        operation: Operation::BrowserActivate,
        name: "browser-activate",
        summary: "Activate a Chromium tab",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/browser/tabs/{tabId}/activate",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::BrowserClose,
        name: "browser-close",
        summary: "Close a Chromium tab",
        method: Method::DELETE,
        path: "/v1/sandboxes/{id}/browser/tabs/{tabId}",
        query: &[],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::BrowserNavigate,
        name: "browser-navigate",
        summary: "Navigate a Chromium tab and wait for load",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/browser/navigate",
        query: &[],
        input: Input::Json(body::<crate::browser::Navigate>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["url"]),
    },
    Spec {
        operation: Operation::BrowserSnapshot,
        name: "browser-snapshot",
        summary: "List visible interactive elements in a Chromium tab by index",
        method: Method::GET,
        path: "/v1/sandboxes/{id}/browser/snapshot",
        query: &[param(
            "tabId",
            Kind::String,
            "Chromium tab id (defaults to active)",
        )],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: defaulted(&[]),
    },
    Spec {
        operation: Operation::BrowserClick,
        name: "browser-click",
        summary: "Click by latest snapshot index or CSS selector in Chromium",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/browser/click",
        query: &[],
        input: Input::Json(body::<crate::browser::Click>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["index"]),
    },
    Spec {
        operation: Operation::BrowserType,
        name: "browser-type",
        summary: "Type by latest snapshot index or CSS selector in Chromium",
        method: Method::POST,
        path: "/v1/sandboxes/{id}/browser/type",
        query: &[],
        input: Input::Json(body::<crate::browser::Type>),
        output: Output::Json,
        rest: None,
        cli: defaulted(&["index", "text"]),
    },
    Spec {
        operation: Operation::SetSecrets,
        name: "set-secrets",
        summary: "Replace a sandbox's secrets",
        method: Method::PUT,
        path: "/v1/sandboxes/{id}/secrets",
        query: &[],
        input: Input::Json(body::<SecretsRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::DeleteSecrets,
        name: "delete-secrets",
        summary: "Remove secrets by name from every sandbox",
        method: Method::POST,
        path: "/v1/secrets/delete",
        query: &[],
        input: Input::Json(body::<DeleteSecretsRequest>),
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::AccessLog,
        name: "access-log",
        summary: "Show proxied network connections: allowed, denied, or allowed but failed to connect",
        method: Method::GET,
        path: "/v1/access-log",
        query: &[
            param(
                "sinceMs",
                Kind::Integer,
                "Start of the window, epoch milliseconds (default two hours ago)",
            ),
            param(
                "untilMs",
                Kind::Integer,
                "End of the window, epoch milliseconds (default now)",
            ),
            param("limit", Kind::Integer, "Maximum entries in this page"),
            param("cursor", Kind::String, "nextCursor from the previous page"),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
    Spec {
        operation: Operation::Events,
        name: "events",
        summary: "Show sandboxes being created, started, stopped and deleted, and changes to their network and secrets, oldest first; pass nextCursor to read on from where the last page ended",
        method: Method::GET,
        path: "/v1/events",
        query: &[
            param(
                "cursor",
                Kind::String,
                "nextCursor from the previous page; leave it out to start from the oldest kept event",
            ),
            param(
                "limit",
                Kind::Integer,
                "Maximum events in this page (default 1000, at most 10000)",
            ),
        ],
        input: Input::None,
        output: Output::Json,
        rest: None,
        cli: PLAIN,
    },
];

pub struct Resolved {
    pub tab_id: Option<String>,
    pub operation: Operation,
    pub id: Option<String>,
    pub query: &'static [Param],
}

fn path_params(template: &str) -> impl Iterator<Item = &str> {
    template
        .split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
}

pub fn resolve(method: &Method, path: &str) -> Option<Resolved> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    SPECS.iter().find_map(|spec| {
        if spec.method != *method {
            return None;
        }
        let template: Vec<&str> = spec.path.trim_matches('/').split('/').collect();
        if template.len() != segments.len() {
            return None;
        }
        let mut id = None;
        let mut tab_id = None;
        for (expected, actual) in template.iter().zip(&segments) {
            if expected.starts_with('{') {
                if actual.is_empty() {
                    return None;
                }
                if *expected == "{tabId}" {
                    tab_id = Some((*actual).to_string());
                } else if *expected == "{port}" {
                    crate::preview_policy::parse_port_str(actual)?;
                } else {
                    id = Some((*actual).to_string());
                }
            } else if expected != actual {
                return None;
            }
        }
        Some(Resolved {
            tab_id,
            operation: spec.operation,
            id,
            query: spec.query,
        })
    })
}

fn kind_schema(kind: Kind, description: &str) -> Value {
    match kind {
        Kind::String => json!({"type": "string", "description": description}),
        Kind::Integer => json!({"type": "integer", "description": description}),
        Kind::Boolean => json!({"type": "boolean", "description": description}),
        Kind::LabelFilters => json!({
            "type": "array",
            "minItems": 1,
            "items": {"type": "string", "pattern": "^[^:]+:", "examples": ["task:fix-tests"]},
            "description": description,
        }),
    }
}

fn describe(spec: &Spec) -> Value {
    let mut properties = Map::new();
    let mut locations = Map::new();
    let mut required = Vec::new();
    let mut positional = Vec::new();
    for name in path_params(spec.path) {
        let (kind, desc) = match name {
            "tabId" => (Kind::String, "Chromium tab id"),
            "port" => (Kind::Integer, "Guest TCP port (1 to 65535)"),
            _ if spec.path.starts_with("/v1/checkpoints/") => {
                (Kind::String, "Checkpoint id or name")
            }
            _ => (Kind::String, "Sandbox id"),
        };
        properties.insert(name.into(), kind_schema(kind, desc));
        locations.insert(name.into(), "path".into());
        required.push(Value::from(name));
        positional.push(Value::from(name));
    }
    positional.extend(spec.cli.positional.iter().map(|name| Value::from(*name)));
    for query in spec.query {
        properties.insert(
            query.name.into(),
            kind_schema(query.kind, query.description),
        );
        locations.insert(query.name.into(), "query".into());
        if query.required {
            required.push(query.name.into());
        }
    }
    let input = match spec.input {
        Input::None => "none",
        Input::Json(schema) => {
            let schema = schema();
            if let Some(Value::Object(body)) = schema.get("properties") {
                for (name, property) in body {
                    properties.insert(name.clone(), property.clone());
                    locations.insert(name.clone(), "body".into());
                }
            }
            if let Some(Value::Array(names)) = schema.get("required") {
                required.extend(names.iter().cloned());
            }
            "json"
        }
        Input::Bytes => {
            properties.insert(
                BYTES_FIELD.into(),
                json!({"type": "string", "description": "File content; @path reads a local file, @- reads stdin"}),
            );
            locations.insert(BYTES_FIELD.into(), "bytes".into());
            required.push(BYTES_FIELD.into());
            "bytes"
        }
    };
    let output = match spec.output {
        Output::Json => "json",
        Output::Events => "events",
        Output::Bytes => "bytes",
        Output::Terminal => "terminal",
    };
    let mut described = json!({
        "name": spec.name,
        "summary": spec.summary,
        "method": spec.method.as_str(),
        "path": spec.path,
        "positional": positional,
        "rest": spec.rest,
        "input": input,
        "output": output,
        "in": locations,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    });
    match spec.cli.render {
        Render::Json => {}
        Render::Image => described["render"] = "image".into(),
        Render::Elements => described["render"] = "elements".into(),
    }
    if spec.cli.default_sandbox {
        described["defaultSandbox"] = true.into();
    }
    if !spec.cli.mcp {
        described["mcp"] = false.into();
    }
    described
}

pub fn catalog() -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commands": SPECS.iter().map(describe).collect::<Vec<_>>(),
    })
}

pub fn catalog_bytes() -> bytes::Bytes {
    static BYTES: std::sync::OnceLock<bytes::Bytes> = std::sync::OnceLock::new();
    BYTES
        .get_or_init(|| {
            bytes::Bytes::from(serde_json::to_vec(&catalog()).expect("command catalog serializes"))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_routes_are_unique() {
        let mut names: Vec<&str> = SPECS.iter().map(|spec| spec.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SPECS.len());
        let mut routes: Vec<String> = SPECS
            .iter()
            .map(|spec| format!("{} {}", spec.method, spec.path))
            .collect();
        routes.sort_unstable();
        routes.dedup();
        assert_eq!(routes.len(), SPECS.len());
    }

    #[test]
    fn every_template_resolves_to_its_own_operation() {
        for spec in SPECS {
            let concrete = spec.path.replace("{id}", "sbx-1").replace("{port}", "8080");
            let resolved = resolve(&spec.method, &concrete).expect(spec.name);
            assert_eq!(resolved.operation, spec.operation, "{}", spec.name);
            assert_eq!(
                resolved.id.as_deref(),
                spec.path.contains("{id}").then_some("sbx-1")
            );
        }
        assert!(resolve(&Method::GET, "/v1/sandboxes/a/b").is_none());
        assert!(resolve(&Method::POST, "/v1/images").is_none());
    }

    #[test]
    fn sdk_fixture_matches_the_catalog() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/typescript/test/fixtures/commands.json");
        let current = json!({"commands": catalog()["commands"]});
        if std::env::var_os("UPDATE_FIXTURES").is_some() {
            let mut text = serde_json::to_string_pretty(&current).unwrap();
            text.push('\n');
            std::fs::write(&path, text).unwrap();
        }
        let fixture = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let fixture: Value = serde_json::from_str(&fixture).unwrap();
        assert_eq!(
            fixture, current,
            "the SDK's catalog fixture is stale; rerun with UPDATE_FIXTURES=1"
        );
    }

    #[test]
    fn catalog_flattens_body_fields_and_marks_locations() {
        let catalog = catalog();
        let commands = catalog["commands"].as_array().unwrap();
        let exec = commands.iter().find(|c| c["name"] == "exec").unwrap();
        assert_eq!(exec["positional"], json!(["id"]));
        assert_eq!(exec["rest"], "argv");
        assert_eq!(exec["output"], "events");
        assert_eq!(exec["in"]["id"], "path");
        assert_eq!(exec["in"]["argv"], "body");
        assert_eq!(
            exec["inputSchema"]["properties"]["timeoutMs"]["type"],
            "integer"
        );
        let required = exec["inputSchema"]["required"].as_array().unwrap();
        assert!(required.contains(&json!("id")) && required.contains(&json!("argv")));
        let create = commands.iter().find(|c| c["name"] == "create").unwrap();
        assert_eq!(
            create["inputSchema"]["properties"]["network"]["properties"]["mode"]["enum"],
            json!(["open", "allowlist", "blocked"])
        );
        let write = commands.iter().find(|c| c["name"] == "write-file").unwrap();
        assert_eq!(write["in"]["content"], "bytes");
        assert_eq!(write["in"]["path"], "query");
        for kept_out in ["commands", "export", "import", "port-proxy"] {
            let spec = commands.iter().find(|c| c["name"] == kept_out).unwrap();
            assert_eq!(spec["mcp"], false, "{kept_out}");
        }
        assert!(exec.get("mcp").is_none());
        assert!(!catalog.to_string().contains("$ref"));
        let cached: Value = serde_json::from_slice(&catalog_bytes()).unwrap();
        assert_eq!(cached, catalog);
    }
}
