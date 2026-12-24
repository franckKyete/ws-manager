use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "ws",
    about = "Multi-repository Git workspace manager using git worktree.",
    version
)]
pub struct Cli {
    #[arg(short = 'v', long = "verbose", help = "Enable debug log output")]
    pub verbose: bool,

    #[arg(
        short = 'c',
        long = "config",
        help = "Path to repositories configuration file"
    )]
    pub config: Option<PathBuf>,

    #[arg(
        short = 'w',
        long = "workspaces-dir",
        help = "Directory for storing workspaces (default: workspaces)"
    )]
    pub workspaces_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    // ==================== 1. Workspace Lifecycle ====================
    #[command(
        alias = "new",
        about = "Create a workspace from parameters or YAML file"
    )]
    Create(CreateArgs),

    #[command(alias = "ls", about = "List all workspaces")]
    List,

    #[command(about = "Display details and live process status for a workspace")]
    Info {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(short = 'w', long = "worker", help = "Run on a named remote SSH worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Run on the default remote SSH worker")]
        remote: bool,
    },

    #[command(alias = "switch", about = "Focus or switch to workspace tmux window")]
    Focus {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
    },

    #[command(
        aliases = ["close", "delete", "rm", "remove"],
        about = "Safely end and close a workspace, pruning all its worktrees"
    )]
    End(EndArgs),

    #[command(about = "Show Git status across all workspace worktrees")]
    Status {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
    },

    #[command(about = "Execute command inside each repo worktree of a workspace")]
    Exec(ExecArgs),

    // ==================== 2. Git Collaboration ====================
    #[command(about = "Push committed changes for workspace repositories to remotes")]
    Push(PushPullArgs),

    #[command(about = "Pull remote updates for workspace repositories")]
    Pull(PushPullArgs),

    // ==================== 3. Worktree & Repo Management ====================
    #[command(
        alias = "workspace",
        about = "Manage repositories inside an existing workspace"
    )]
    Repo(RepoCommandArgs),

    #[command(about = "Lock repository worktree (read-only)")]
    Lock {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository name (%<repo>)")]
        repo: Option<String>,
    },

    #[command(about = "Unlock repository worktree (writable)")]
    Unlock {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository name (%<repo>)")]
        repo: Option<String>,
    },

    // ==================== 4. Service Runtime & Multiplexers ====================
    #[command(aliases = ["launch", "run"], about = "Start workspace services concurrently")]
    Start(StartArgs),

    #[command(about = "Attach to a running workspace session")]
    Attach(AttachArgs),

    #[command(alias = "kill", about = "Stop running workspace background session")]
    Stop {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(short = 'w', long = "worker", help = "Stop services on a named remote SSH worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Stop services on the default remote SSH worker")]
        remote: bool,
    },

    #[command(about = "Restart running workspace services")]
    Restart {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Services to restart (%<repo>)")]
        repos: Vec<String>,
        #[arg(short = 'w', long = "worker", help = "Restart services on a named remote SSH worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Restart services on the default remote SSH worker")]
        remote: bool,
    },

    #[command(about = "View service logs")]
    Logs(LogsArgs),

    #[command(about = "Connect raw terminal I/O bridge to a running workspace service")]
    Bridge {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository service name (%<repo>)")]
        repo: Option<String>,
    },

    // ==================== 5. Developer Shell & Environment ====================
    #[command(aliases = ["enter", "open"], about = "Open interactive subshell inside workspace or worktree")]
    Shell {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository worktree name to open subshell into (%<repo>)")]
        worktree: Option<String>,
        #[arg(short = 'w', long = "worker", help = "Open interactive shell on a named remote SSH worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Open interactive shell on the default remote SSH worker")]
        remote: bool,
        #[arg(long = "no-sync", help = "Skip pre-command sync to the worker")]
        no_sync: bool,
    },

    #[command(about = "Inspect or sync environment variables for a workspace")]
    Env(EnvArgs),

    #[command(about = "Run setup scripts and environment variable sync for a workspace")]
    Setup(SetupArgs),

    #[command(about = "Run or inspect workspace lifecycle stages")]
    Lifecycle(LifecycleCommandArgs),

    // ==================== 6. Project & Bare Repositories ====================
    #[command(about = "Manage project-wide bare repositories")]
    Project(ProjectCommandArgs),

    #[command(about = "Initialize project and clone bare repositories")]
    Init {
        #[arg(help = "Git repository URLs")]
        urls: Vec<String>,
        #[arg(
            long = "yes",
            help = "Non-interactive: accept detected default base branches"
        )]
        yes: bool,
    },

    #[command(about = "Add and clone a new bare repository")]
    Add {
        #[arg(help = "Git repository URL or name=URL")]
        url: String,
        #[arg(
            long = "yes",
            help = "Non-interactive: accept detected default base branches"
        )]
        yes: bool,
    },

    #[command(about = "Fetch updates in all bare repositories")]
    Fetch,

    #[command(about = "Sync and prune worktrees")]
    Sync,

    #[command(about = "Run system health checks and diagnostics")]
    Doctor,

    #[command(about = "Antigravity AI agent workspace health check")]
    Antigravity,

    // ==================== 7. wshub Cloud Integration ====================
    #[command(about = "Collaborate, clone, publish, sync, and manage secrets with wshub")]
    Hub(HubCommandArgs),

    #[command(about = "Clone and replicate a project from wshub")]
    Clone {
        #[arg(help = "Project identifier (e.g. 'org/project' or 'project')")]
        project: String,
        #[arg(help = "Target directory path (optional)")]
        target_dir: Option<PathBuf>,
    },

    // ==================== 8. Completions, Daemon & Service ====================
    #[command(about = "Generate or install shell completion scripts")]
    Completion {
        #[arg(help = "Shell type: zsh, bash, fish, install (default: zsh)")]
        shell: Option<String>,
        #[arg(long, help = "Install completion script into user shell configuration")]
        install: bool,
    },

    #[command(name = "_complete", hide = true)]
    InternalComplete {
        query_type: String,
        query_args: Vec<String>,
    },

    #[command(about = "Manage or run global background daemon")]
    Daemon {
        #[arg(
            long,
            default_value = "15",
            help = "Worker loop tick interval in seconds"
        )]
        tick: u64,
        #[command(subcommand)]
        action: Option<DaemonAction>,
    },

    #[command(about = "Manage systemd user service (ws.service)")]
    Service {
        #[command(subcommand)]
        action: Option<ServiceAction>,
    },

    #[command(about = "Track local activity and sync time reports")]
    Activity(ActivityCommandArgs),

    // ==================== 9. Remote SSH Workers & Toolchains ====================
    #[command(alias = "tc", about = "Inspect and manage project toolchain dependencies (mise tools & system packages)")]
    Toolchain(ToolchainCommandArgs),

    #[command(about = "Manage and sync remote SSH worker machines")]
    Worker(WorkerCommandArgs),

    #[command(name = "_worker-agent", hide = true)]
    InternalWorkerAgent,

    #[command(name = "_worker-daemon", hide = true)]
    InternalWorkerDaemon(WorkerDaemonArgs),

    #[command(name = "_workspace-daemon", hide = true)]
    InternalWorkspaceDaemon {
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        log_dir: Option<PathBuf>,
        #[arg(long)]
        specs_file: PathBuf,
    },
}

// Subcommand Argument Structs

#[derive(Args, Debug)]
pub struct CreateArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(
        short = 'f',
        long = "file",
        help = "Path to workspace YAML configuration file"
    )]
    pub file: Option<PathBuf>,

    #[arg(
        long = "setup",
        help = "Run setup scripts and sync environment variables after creation"
    )]
    pub setup: bool,

    #[arg(
        long = "cmd",
        visible_alias = "command",
        help = "Command to run in workspace tmux window"
    )]
    pub tmux_cmd: Option<String>,

    #[arg(
        long = "no-tmux",
        help = "Skip creating a tmux window for this workspace"
    )]
    pub no_tmux: bool,

    #[arg(
        short = 't',
        long = "target",
        visible_aliases = ["target-branch", "base", "from"],
        help = "Base branch to create workspace branches from"
    )]
    pub target_branch: Option<String>,

    #[arg(
        long = "yes",
        help = "Non-interactive: accept detected default base branches"
    )]
    pub yes: bool,

    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub extra_args: Vec<String>,
}

#[derive(Args, Debug)]
pub struct EndArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(
        long = "no-merge",
        help = "Allow closing even if committed branches are not merged"
    )]
    pub no_merge: bool,

    #[arg(
        short = 'f',
        long = "force",
        help = "Force close regardless of uncommitted changes"
    )]
    pub force: bool,

    #[arg(
        long = "delete-branch",
        help = "Also delete the Git branch from the bare repository store"
    )]
    pub delete_branch: bool,

    #[arg(
        short = 't',
        long = "target",
        visible_alias = "target-branch",
        help = "Target base branch"
    )]
    pub target_branch: Option<String>,

    #[arg(long = "no-tmux", help = "Skip removing the workspace tmux window")]
    pub no_tmux: bool,
}

#[derive(Args, Debug)]
pub struct ExecArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Repository names (%<repo>)")]
    pub repos: Vec<String>,

    #[arg(long = "all", help = "Execute across all worktrees in workspace")]
    pub all: bool,

    #[arg(short = 'w', long = "worker", help = "Execute on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "Execute on the default remote SSH worker")]
    pub remote: bool,

    #[arg(long = "no-sync", help = "Skip pre-command delta sync to the worker")]
    pub no_sync: bool,

    #[arg(
        long = "pull",
        value_name = "PATH",
        help = "Pull artifact/file paths back from the worker after execution (repeatable)"
    )]
    pub pull: Vec<String>,

    #[arg(
        last = true,
        allow_hyphen_values = true,
        help = "Command to execute (after --)"
    )]
    pub command: Vec<String>,
}

#[derive(Args, Debug)]
pub struct PushPullArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Repository names (%<repo>)")]
    pub repos: Vec<String>,

    #[arg(long = "repos", help = "Comma-separated list of repository names")]
    pub repos_flag: Option<String>,

    #[arg(long = "remote", default_value = "origin", help = "Git remote name")]
    pub remote: String,
}

#[derive(Args, Debug)]
pub struct RepoCommandArgs {
    #[command(subcommand)]
    pub action: Option<RepoAction>,
}

#[derive(Subcommand, Debug)]
pub enum RepoAction {
    #[command(
        alias = "add-repo",
        about = "Add a repository worktree to an existing workspace"
    )]
    Add {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository specification (%<repo>[:branch])")]
        repo: Option<String>,
        #[arg(help = "Target branch name")]
        branch: Option<String>,
        #[arg(
            long = "base",
            visible_aliases = ["target", "from"],
            help = "Base branch for a newly created branch (one-shot override)"
        )]
        base: Option<String>,
        #[arg(long = "existing")]
        existing: bool,
        #[arg(
            long = "yes",
            help = "Non-interactive: accept detected default base branches"
        )]
        yes: bool,
    },
    #[command(aliases = ["rm", "remove-repo"], about = "Remove a repository worktree from a workspace")]
    Remove {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository name (%<repo>)")]
        repo: Option<String>,
        #[arg(long = "delete-branch")]
        delete_branch: bool,
    },
    #[command(
        alias = "freeze",
        about = "Lock repository worktree (mark files read-only)"
    )]
    Lock {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository name (%<repo>)")]
        repo: Option<String>,
    },
    #[command(
        alias = "unfreeze",
        about = "Unlock repository worktree (restore write permissions)"
    )]
    Unlock {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository name (%<repo>)")]
        repo: Option<String>,
    },
}

#[derive(Args, Debug)]
pub struct StartArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Services to start (%<repo>)")]
    pub repos: Vec<String>,

    #[arg(long = "all", help = "Start all services in workspace")]
    pub all: bool,

    #[arg(
        long = "repos",
        visible_alias = "only",
        help = "Comma-separated list of services"
    )]
    pub repos_flag: Option<String>,

    #[arg(
        long = "attach",
        help = "Focus or connect directly to a single service"
    )]
    pub attach: Option<String>,

    #[arg(long = "tmux", help = "Launch in tmux session")]
    pub tmux: bool,

    #[arg(short = 'z', long = "zellij", help = "Launch in Zellij session")]
    pub zellij: bool,

    #[arg(
        short = 't',
        long = "terminal",
        help = "Launch in separate terminal windows/tabs"
    )]
    pub terminal: bool,

    #[arg(
        long = "stream",
        help = "Stream raw stdout/stderr without interactive TUI"
    )]
    pub stream: bool,

    #[arg(
        short = 'd',
        long = "daemon",
        visible_alias = "background",
        help = "Launch detached in background daemon"
    )]
    pub daemon: bool,

    #[arg(
        short = 's',
        long = "switch",
        help = "Zero-downtime switch to target presentation engine"
    )]
    pub switch: bool,

    #[arg(short = 'm', long = "mode", help = "Multiplexer/UI mode")]
    pub mode: Option<String>,

    #[arg(long = "interface", visible_aliases = ["iface", "lan-interface"], help = "Network interface name or type")]
    pub interface: Option<String>,

    #[arg(
        long = "ip",
        visible_alias = "lan-ip",
        help = "Explicit host LAN IP override"
    )]
    pub lan_ip: Option<String>,

    #[arg(short = 'w', long = "worker", help = "Start services on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "Start services on the default remote SSH worker")]
    pub remote: bool,

    #[arg(long = "no-sync", help = "Skip pre-start delta sync to the worker")]
    pub no_sync: bool,

    #[arg(
        long = "no-watch",
        help = "Do not auto-start the background file-sync watcher on remote launch"
    )]
    pub no_watch: bool,

    #[arg(
        long = "expose-lan",
        help = "Bind remote port tunnels on 0.0.0.0 (LAN) and resolve SERVICE_URL_LAN to this machine's LAN IP"
    )]
    pub expose_lan: bool,
}

#[derive(Args, Debug)]
pub struct AttachArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Service name to focus (%<repo>)")]
    pub repo: Option<String>,

    #[arg(long = "all", help = "Attach in multi-pane grid view")]
    pub all: bool,

    #[arg(
        short = 's',
        long = "switch",
        help = "Zero-downtime switch presentation engine"
    )]
    pub switch: bool,

    #[arg(long = "tmux", help = "Attach using tmux backend")]
    pub tmux: bool,

    #[arg(short = 'z', long = "zellij", help = "Attach using Zellij backend")]
    pub zellij: bool,

    #[arg(short = 'm', long = "mode", help = "Multiplexer engine backend")]
    pub mode: Option<String>,

    #[arg(short = 'w', long = "worker", help = "Attach to services on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "Attach to services on the default remote SSH worker")]
    pub remote: bool,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Service name (%<repo>)")]
    pub repo: Option<String>,

    #[arg(short = 'f', long = "follow", help = "Follow log output")]
    pub follow: bool,

    #[arg(
        short = 'n',
        long = "lines",
        default_value = "50",
        help = "Number of lines to display"
    )]
    pub lines: usize,

    #[arg(short = 'w', long = "worker", help = "View logs on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "View logs on the default remote SSH worker")]
    pub remote: bool,
}

#[derive(Args, Debug)]
pub struct EnvArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Repository name (%<repo>)")]
    pub repo: Option<String>,

    #[arg(
        long = "sync",
        help = "Sync resolved environment variables into worktree .env files"
    )]
    pub sync: bool,

    #[arg(long = "interface", visible_aliases = ["iface", "lan-interface"], help = "Network interface name or type")]
    pub interface: Option<String>,

    #[arg(
        long = "ip",
        visible_alias = "lan-ip",
        help = "Explicit host LAN IP override"
    )]
    pub lan_ip: Option<String>,
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    #[arg(help = "Workspace name (@<name>)")]
    pub name: Option<String>,

    #[arg(help = "Repository names to setup (%<repo>)")]
    pub repos: Vec<String>,

    #[arg(long = "all", help = "Setup all repositories in the workspace")]
    pub all: bool,

    #[arg(long = "dry-run", help = "Print setup commands without executing them")]
    pub dry_run: bool,

    #[arg(
        long = "skip-scripts",
        help = "Only sync environment variables without running setup scripts"
    )]
    pub skip_scripts: bool,

    #[arg(long = "interface", visible_aliases = ["iface", "lan-interface"], help = "Network interface name or type")]
    pub interface: Option<String>,

    #[arg(
        long = "ip",
        visible_alias = "lan-ip",
        help = "Explicit host LAN IP override"
    )]
    pub lan_ip: Option<String>,

    #[arg(short = 'w', long = "worker", help = "Run setup on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "Run setup on the default remote SSH worker")]
    pub remote: bool,

    #[arg(long = "no-sync", help = "Skip pre-setup delta sync to the worker")]
    pub no_sync: bool,
}

#[derive(Args, Debug)]
pub struct ProjectCommandArgs {
    #[command(subcommand)]
    pub action: Option<ProjectAction>,
}

#[derive(Subcommand, Debug)]
pub enum ProjectAction {
    #[command(about = "Initialize project and clone bare repositories")]
    Init {
        urls: Vec<String>,
        #[arg(
            long = "yes",
            help = "Non-interactive: accept detected default base branches"
        )]
        yes: bool,
    },
    #[command(about = "Add and clone a new bare repository")]
    Add {
        url: String,
        #[arg(
            long = "yes",
            help = "Non-interactive: accept detected default base branches"
        )]
        yes: bool,
    },
    #[command(about = "Fetch updates in all bare repositories")]
    Fetch,
    #[command(about = "Sync and prune worktrees")]
    Sync,
    #[command(alias = "ls", about = "List all registered projects")]
    List,
    #[command(about = "Register a project in the global registry")]
    Register { path: Option<PathBuf> },
    #[command(about = "Unregister a project from the global registry")]
    Unregister { path: Option<PathBuf> },
    #[command(about = "Migrate project configuration/state")]
    Migrate {
        #[command(subcommand)]
        action: ProjectMigrateAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectMigrateAction {
    #[command(about = "Migrate ws-project.yml and workspace state to lifecycle schema v3")]
    Lifecycle {
        #[arg(long = "dry-run", help = "Show migration plan without writing changes")]
        dry_run: bool,
        #[arg(long = "yes", help = "Apply migration without confirmation prompt")]
        yes: bool,
        #[arg(
            long = "no-backup",
            help = "Do not create a backup of the configuration file"
        )]
        no_backup: bool,
        #[arg(
            long = "stage-name",
            default_value = "install",
            help = "Setup stage name for migrated legacy/setup commands"
        )]
        stage_name: String,
        #[arg(
            long = "source",
            default_value = "auto",
            help = "Migration source: auto|legacy|v1"
        )]
        source: String,
        #[arg(long = "no-state", help = "Do not migrate workspace lifecycle state")]
        no_state: bool,
        #[arg(long = "reset-state", help = "Reset lifecycle state before migration")]
        reset_state: bool,
    },
    #[command(about = "Rename legacy repositories.yml to ws-project.yml")]
    Config {
        #[arg(long = "dry-run", help = "Show rename plan without changing files")]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
#[command(
    about = "Run or inspect workspace lifecycle stages",
    long_about = "Run or inspect workspace lifecycle stages.\n\n\
The workspace is inferred from the current directory when @workspace is omitted.\n\
When @workspace, %repo and --all are all omitted, the repository is inferred from\n\
the current directory. Stage names must be prefixed with '+' (for example\n\
'+configure', '+install', '+pre_launch'). With no stages, 'run' executes\n\
configure followed by every setup stage in order.",
    override_usage = "ws lifecycle [@workspace] [%repo ...] run [--all] [+stage ...] [flags]\n       ws lifecycle [@workspace] [%repo ...] status [+stage ...]"
)]
pub struct LifecycleCommandArgs {
    #[arg(
        value_name = "ARGS",
        num_args = 0..,
        help = "Positional arguments: [@workspace] [%repo ...] run|status [+stage ...]"
    )]
    pub raw: Vec<String>,

    #[arg(long = "all", help = "Run for all repositories in the workspace")]
    pub all: bool,

    #[arg(
        long = "force",
        help = "Force re-run even if stage is marked completed"
    )]
    pub force: bool,

    #[arg(long = "dry-run", help = "Show commands without executing them")]
    pub dry_run: bool,

    #[arg(
        long = "skip-configure",
        help = "Skip automatic configure stage before setup stages"
    )]
    pub skip_configure: bool,

    #[arg(long = "interface", visible_aliases = ["iface", "lan-interface"], help = "Network interface name or type")]
    pub interface: Option<String>,

    #[arg(
        long = "ip",
        visible_alias = "lan-ip",
        help = "Explicit host LAN IP override"
    )]
    pub lan_ip: Option<String>,

    #[arg(short = 'w', long = "worker", help = "Run lifecycle on a named remote SSH worker")]
    pub worker: Option<String>,

    #[arg(long = "remote", help = "Run lifecycle on the default remote SSH worker")]
    pub remote: bool,

    #[arg(long = "no-sync", help = "Skip pre-command delta sync to the worker")]
    pub no_sync: bool,
}

#[derive(Args, Debug)]
pub struct HubCommandArgs {
    #[command(subcommand)]
    pub action: Option<HubAction>,
}

#[derive(Subcommand, Debug)]
pub enum HubAction {
    #[command(about = "Discover wshub instances on local network (LAN)")]
    Discover {
        #[arg(
            short = 't',
            long = "timeout",
            default_value = "1500",
            help = "Discovery listen timeout in milliseconds"
        )]
        timeout: u64,
        #[arg(
            long = "set",
            help = "Save the discovered hub as the active endpoint in configuration"
        )]
        set: bool,
    },
    #[command(about = "Authenticate with wshub")]
    Login {
        #[arg(long = "url")]
        url: Option<String>,
        #[arg(long = "token")]
        token: Option<String>,
        #[arg(short = 'u', long = "username")]
        username: Option<String>,
        #[arg(short = 'p', long = "password")]
        password: Option<String>,
        #[arg(
            long = "discover",
            help = "Auto-discover wshub on LAN if --url is not provided"
        )]
        discover: bool,
    },
    #[command(about = "Display active wshub user profile and session")]
    Whoami,
    #[command(about = "Log out and clear saved wshub credentials")]
    Logout,
    #[command(about = "Clone and replicate a project from wshub")]
    Clone {
        project: String,
        target_dir: Option<PathBuf>,
    },
    #[command(about = "Publish local workspace project definition to wshub")]
    Publish {
        project: Option<String>,
        #[arg(short = 'd', long = "description")]
        description: Option<String>,
    },
    #[command(about = "Push updated project blueprint to wshub")]
    Push {
        #[arg(short = 'm', long = "message", default_value = "Update configuration")]
        message: String,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Pull latest project blueprint and clone new bare repos from wshub")]
    Pull {
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Check project revision status against wshub")]
    Status {
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Synchronize project blueprint, bare repos, and secrets from wshub")]
    Sync {
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Manage cross-machine workspace session state")]
    State {
        #[command(subcommand)]
        action: HubStateAction,
    },
    #[command(about = "Restore workspace state from wshub on this machine")]
    Resume {
        #[arg(help = "Workspace name (@<name>)")]
        workspace: String,
        #[arg(long = "project")]
        project: Option<String>,
        #[arg(long = "no-wip")]
        no_wip: bool,
    },
    #[command(
        alias = "autosave",
        about = "Manage periodic automatic workspace saving to wshub"
    )]
    AutoSave {
        #[command(subcommand)]
        action: Option<HubAutoSaveAction>,
    },
    #[command(about = "Manage zero-Git encrypted secrets in wshub vault")]
    Secret {
        #[command(subcommand)]
        action: HubSecretAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum HubStateAction {
    #[command(about = "Save workspace state to wshub")]
    Save {
        #[arg(help = "Workspace name (@<name>)")]
        workspace: String,
        #[arg(long = "project")]
        project: Option<String>,
        #[arg(long = "no-wip")]
        no_wip: bool,
        #[arg(long = "auto")]
        auto: bool,
    },
    #[command(about = "Restore workspace state from wshub")]
    Restore {
        #[arg(help = "Workspace name (@<name>)")]
        workspace: String,
        #[arg(long = "project")]
        project: Option<String>,
        #[arg(long = "no-wip")]
        no_wip: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum HubAutoSaveAction {
    #[command(about = "Show status of automatic hub saving")]
    Status,
    #[command(about = "Start background auto-save daemon")]
    Start {
        #[arg(long = "interval")]
        interval: Option<String>,
        #[arg(long = "project")]
        project: Option<String>,
        #[arg(short = 'd', long = "daemon", default_value = "true")]
        daemon: bool,
    },
    #[command(about = "Stop background auto-save daemon")]
    Stop,
    #[command(about = "Run auto-save loop in the foreground")]
    Run {
        #[arg(long = "interval")]
        interval: Option<String>,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Check and save any changed workspaces immediately")]
    Once {
        #[arg(long = "project")]
        project: Option<String>,
        #[arg(long = "force")]
        force: bool,
    },
    #[command(about = "Run global auto-save daemon in foreground")]
    Daemon {
        #[arg(long = "tick", default_value = "15")]
        tick: u64,
    },
    #[command(about = "Manage systemd user service")]
    Service {
        #[command(subcommand)]
        action: Option<ServiceAction>,
    },
}

#[derive(Subcommand, Debug)]
pub enum HubSecretAction {
    #[command(about = "List project secrets in vault")]
    List {
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Set an encrypted secret in wshub vault")]
    Set {
        key: String,
        value: String,
        #[arg(long = "repo", help = "Repository name (%<repo>)")]
        repo: Option<String>,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Get a secret value from wshub vault")]
    Get {
        key: String,
        #[arg(long = "repo", help = "Repository name (%<repo>)")]
        repo: Option<String>,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Delete a secret from wshub vault")]
    Delete {
        key: String,
        #[arg(long = "repo", help = "Repository name (%<repo>)")]
        repo: Option<String>,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Upload and encrypt a sensitive file")]
    Upload {
        file_path: String,
        #[arg(long = "project")]
        project: Option<String>,
    },
    #[command(about = "Download and decrypt sensitive files")]
    Pull {
        #[arg(long = "project")]
        project: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum DaemonAction {
    #[command(about = "Run global daemon in foreground")]
    Run,
}

#[derive(Subcommand, Debug)]
pub enum ServiceAction {
    #[command(about = "Install, enable, and start ws.service")]
    Install,
    #[command(about = "Stop, disable, and remove ws.service")]
    Uninstall,
    #[command(about = "Start ws.service via systemctl")]
    Start,
    #[command(about = "Stop ws.service via systemctl")]
    Stop,
    #[command(about = "Restart ws.service via systemctl")]
    Restart,
    #[command(about = "Enable ws.service on boot")]
    Enable,
    #[command(about = "Disable ws.service on boot")]
    Disable,
    #[command(about = "Show systemd status of ws.service")]
    Status,
    #[command(about = "Stream journalctl logs for ws.service")]
    Logs {
        #[arg(short = 'f', long = "follow", default_value = "true")]
        follow: bool,
        #[arg(short = 'n', long = "lines", default_value = "50")]
        lines: usize,
    },
}

#[derive(Args, Debug)]
pub struct ActivityCommandArgs {
    #[command(subcommand)]
    pub action: Option<ActivityAction>,
}

#[derive(Subcommand, Debug)]
pub enum ActivityAction {
    #[command(about = "Show activity collector, daemon, DB and sync status")]
    Status {
        #[arg(long, help = "Output machine-readable JSON")]
        json: bool,
        #[arg(long, help = "Output compact Waybar JSON")]
        waybar: bool,
        #[arg(long, help = "Recompute rollups before reading (default: read-only)")]
        fresh: bool,
        #[arg(long, help = "Include daemon performance counters")]
        stats: bool,
    },
    #[command(about = "Report time spent by project, workspace and repo")]
    Report {
        #[arg(long, help = "Report today (default)")]
        day: bool,
        #[arg(long, help = "Report the last 7 days")]
        week: bool,
        #[arg(long, help = "Report the last 30 days")]
        month: bool,
        #[arg(long, help = "Start date/time (YYYY-MM-DD or RFC3339)")]
        from: Option<String>,
        #[arg(long, help = "End date/time (exclusive, YYYY-MM-DD or RFC3339)")]
        to: Option<String>,
        #[arg(long, help = "Filter by project name or id")]
        project: Option<String>,
        #[arg(long, help = "Filter by repository name")]
        repo: Option<String>,
        #[arg(long, help = "Filter by workspace name")]
        workspace: Option<String>,
        #[arg(
            long,
            help = "Filter by device id (not applied to local bucketing; hub views only)"
        )]
        device: Option<String>,
        #[arg(
            long,
            help = "Display timezone (not applied to local bucketing; hub views only)"
        )]
        tz: Option<String>,
        #[arg(long, help = "Output JSON")]
        json: bool,
        #[arg(long, help = "Output CSV")]
        csv: bool,
        #[arg(long, help = "Recompute rollups before reading (default: read-only)")]
        fresh: bool,
    },
    #[command(about = "Show a dense local-aligned activity snapshot")]
    Snapshot {
        #[arg(long, default_value = "today", help = "Range: today, week or month")]
        range: String,
        #[arg(long, help = "Filter by project name or id")]
        project: Option<String>,
        #[arg(long, help = "Output JSON")]
        json: bool,
        #[arg(long, help = "Recompute rollups before reading (default: read-only)")]
        fresh: bool,
    },
    #[command(about = "Show presence state and computer usage totals")]
    Presence {
        #[arg(long, default_value = "today", help = "Range: today, week or month")]
        range: String,
        #[arg(long, help = "Output JSON")]
        json: bool,
        #[arg(long, help = "Recompute rollups before reading (default: read-only)")]
        fresh: bool,
        #[command(subcommand)]
        action: Option<ActivityPresenceAction>,
    },
    #[command(about = "Show time-series activity buckets")]
    Series {
        #[arg(long, help = "Report today (default)")]
        day: bool,
        #[arg(long, help = "Report the last 7 days")]
        week: bool,
        #[arg(long, help = "Report the last 30 days")]
        month: bool,
        #[arg(long, help = "Start date/time (YYYY-MM-DD or RFC3339)")]
        from: Option<String>,
        #[arg(long, help = "End date/time (exclusive, YYYY-MM-DD or RFC3339)")]
        to: Option<String>,
        #[arg(long, help = "Bucket step: hour or day", default_value = "hour")]
        step: String,
        #[arg(long, help = "Filter by project name or id")]
        project: Option<String>,
        #[arg(long, help = "Filter by repository name")]
        repo: Option<String>,
        #[arg(long, help = "Filter by workspace name")]
        workspace: Option<String>,
        #[arg(
            long,
            help = "Group series by: none or project",
            default_value = "none"
        )]
        group_by: String,
        #[arg(long, help = "Output JSON (default)")]
        json: bool,
        #[arg(long, help = "Recompute rollups before reading (default: read-only)")]
        fresh: bool,
    },
    #[command(about = "Open the GTK activity dashboard (requires ws-dashboard build)")]
    Dashboard,
    #[command(about = "Sync pending activity aggregates to wshub")]
    Sync {
        #[arg(long, help = "Sync only this project")]
        project: Option<String>,
        #[arg(long, help = "Ignore backoff and force a sync pass")]
        force: bool,
        #[command(subcommand)]
        action: Option<ActivitySyncAction>,
    },
    #[command(about = "Export raw local activity events")]
    Export {
        #[arg(long, help = "Export raw events (required)")]
        raw: bool,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        csv: bool,
    },
    #[command(about = "Prune old raw events")]
    Prune {
        #[arg(long, help = "Delete raw events before this date")]
        before: Option<String>,
        #[arg(long, help = "Show what would be deleted")]
        dry_run: bool,
    },
    #[command(
        about = "Recompute activity buckets/spans from raw events (fixes overlap double-counting)"
    )]
    Recompute {
        #[arg(long, default_value = "today", help = "Range to recompute: today")]
        range: String,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
        #[arg(long, help = "Proceed even if the daemon appears to be running")]
        force: bool,
    },
    #[command(about = "Install or uninstall shell command hooks")]
    Shell {
        #[command(subcommand)]
        action: ActivityShellAction,
    },
    #[command(about = "Enable local activity collection")]
    Enable {
        #[arg(long)]
        yes: bool,
    },
    #[command(about = "Disable local activity collection")]
    Disable,
    #[command(about = "Pause local activity collection")]
    Pause,
    #[command(about = "Resume local activity collection")]
    Resume,
    #[command(about = "Delete local activity data")]
    Clear {
        #[arg(long)]
        yes: bool,
    },
    #[command(about = "Manage this device identity")]
    Device {
        #[command(subcommand)]
        action: ActivityDeviceAction,
    },
    #[command(about = "Inspect and migrate legacy activity project IDs")]
    Ids {
        #[command(subcommand)]
        action: ActivityIdsAction,
    },
    #[command(
        about = "Record a shell command event (used by shell hooks)",
        hide = true
    )]
    Record {
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        exit: Option<i64>,
        #[arg(long)]
        dur: Option<i64>,
        #[arg(long)]
        ts: Option<i64>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ActivitySyncAction {
    #[command(about = "Enable hub sync for a project or all projects")]
    Enable {
        #[arg(long)]
        project: Option<String>,
    },
    #[command(about = "Disable hub sync for a project or all projects")]
    Disable {
        #[arg(long)]
        project: Option<String>,
    },
    #[command(about = "Delete synced activity history from wshub for this user")]
    Purge {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ActivityShellAction {
    #[command(about = "Install shell hooks for command tracking")]
    Install {
        #[arg(long, help = "Shell: bash, zsh, fish (default: auto-detect)")]
        shell: Option<String>,
        #[arg(long, help = "Target rc/config file path")]
        file: Option<String>,
    },
    #[command(about = "Uninstall shell hooks")]
    Uninstall {
        #[arg(long)]
        shell: Option<String>,
        #[arg(long)]
        file: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ActivityPresenceAction {
    #[command(about = "Set manual presence state (for hooks/testing)")]
    Set {
        #[arg(help = "State: active, idle, away, locked, asleep")]
        state: String,
    },
    #[command(about = "Set or clear a work/leisure/neutral category override")]
    Category {
        #[arg(help = "Category: work, leisure, neutral, auto")]
        category: String,
        #[arg(long, help = "Duration (e.g. 30m, 1h, 2h). Omit for until cleared")]
        r#for: Option<String>,
        #[arg(long, help = "Apply to current focus interval only (default: global)")]
        current: bool,
    },
    #[command(about = "Explain how the current focused window is classified")]
    Explain {
        #[arg(long, help = "Output JSON")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ActivityDeviceAction {
    #[command(about = "Rename this device as shown in reports and wshub")]
    Rename {
        #[arg(help = "New device name")]
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ActivityIdsAction {
    #[command(about = "List canonical and legacy project IDs found in local activity data")]
    List,
    #[command(about = "Migrate legacy path:<dir> IDs to canonical activity.project_id values")]
    Migrate {
        #[arg(long, help = "Show what would change without modifying data")]
        dry_run: bool,
        #[arg(
            long,
            help = "Keep legacy aggregates instead of rebuilding from raw events"
        )]
        keep_aggregates: bool,
        #[arg(long, help = "Skip confirmation prompt")]
        yes: bool,
    },
}


// ==================== Remote SSH Workers CLI ====================

#[derive(Args, Debug)]
pub struct ToolchainCommandArgs {
    #[command(subcommand)]
    pub action: Option<ToolchainAction>,
}

#[derive(Subcommand, Debug)]
pub enum ToolchainAction {
    #[command(alias = "ls", about = "List auto-detected and declared toolchain dependencies")]
    List {
        #[arg(help = "Optional repository filter (%<repo>)")]
        repo: Option<String>,
    },

    #[command(about = "Add a mise tool, system package (--sys), or PHP extension (--php-ext) to ws-project.yml")]
    Add {
        #[arg(help = "Tool spec (e.g. 'java@temurin-17', 'ripgrep') or package/extension name")]
        spec: String,
        #[arg(help = "Optional target repository (%<repo>); defaults to project root")]
        repo: Option<String>,
        #[arg(long = "sys", help = "Add as a canonical OS system package (e.g. postgresql-client)")]
        sys: bool,
        #[arg(long = "php-ext", help = "Add as a PHP extension (e.g. redis, pdo_pgsql)")]
        php_ext: bool,
    },

    #[command(aliases = ["rm", "delete"], about = "Remove a declared tool, system package (--sys), or PHP extension (--php-ext)")]
    Remove {
        #[arg(help = "Tool, package, or extension name to remove")]
        name: String,
        #[arg(help = "Optional target repository (%<repo>); defaults to project root")]
        repo: Option<String>,
        #[arg(long = "sys", help = "Remove from system_packages")]
        sys: bool,
        #[arg(long = "php-ext", help = "Remove from php_extensions")]
        php_ext: bool,
    },
}

#[derive(Args, Debug)]
pub struct WorkerCommandArgs {
    #[command(subcommand)]
    pub action: Option<WorkerAction>,
}

#[derive(Subcommand, Debug)]
pub enum WorkerAction {
    #[command(
        about = "Enable this machine to accept remote ws worker connections (verifies sshd, mise, and optional docker/podman for backing services)"
    )]
    Enable {
        #[arg(
            long = "remote-root",
            default_value = "~/ws-workers",
            help = "Allowed base directory on this worker for mirrored projects"
        )]
        remote_root: String,
        #[arg(
            long = "ssh-port",
            help = "Local SSH server port to verify (default: auto-detected from sshd_config or 22)"
        )]
        ssh_port: Option<u16>,
        #[arg(
            long = "runtime",
            help = "Container runtime for backing services on this worker: docker or podman (default: auto-detect)"
        )]
        runtime: Option<String>,
        #[arg(
            long = "allow-sys-packages",
            help = "Allow remote clients to install detected OS system packages via passwordless sudo"
        )]
        allow_sys_packages: bool,
    },

    #[command(about = "Disable this machine from accepting remote ws worker connections")]
    Disable,

    #[command(
        about = "Verify SSH + worker opt-in, interactively warm toolchains, and register a remote worker"
    )]
    Add {
        #[arg(help = "Worker alias name (e.g. 'buildbox', 'cloud-gpu')")]
        name: String,
        #[arg(help = "SSH host, IP, or ~/.ssh/config Host alias")]
        host: String,
        #[arg(short = 'u', long = "user", help = "SSH username override")]
        user: Option<String>,
        #[arg(short = 'p', long = "port", help = "SSH port override")]
        port: Option<u16>,
        #[arg(short = 'i', long = "identity", help = "SSH private key path override")]
        identity: Option<String>,
        #[arg(
            long = "remote-root",
            default_value = "~/ws-workers",
            help = "Base directory for mirrored projects on the worker"
        )]
        remote_root: String,
        #[arg(long = "ws-bin", default_value = "ws", help = "Path to ws binary on the worker")]
        ws_bin: String,
        #[arg(long = "default", help = "Set this worker as the global default")]
        default: bool,
        #[arg(long = "yes", help = "Non-interactive: skip prompts and accept defaults")]
        yes: bool,
        #[arg(long = "no-warm", help = "Skip interactive toolchain warm-up after registration")]
        no_warm: bool,
    },

    #[command(alias = "ls", about = "List configured remote SSH workers")]
    List,

    #[command(aliases = ["rm", "delete"], about = "Remove a configured worker")]
    Remove {
        #[arg(help = "Worker name to remove")]
        name: String,
    },

    #[command(alias = "use", about = "Set the default remote worker (globally or for the current project)")]
    Default {
        #[arg(help = "Worker name to set as default")]
        name: String,
        #[arg(
            short = 'p',
            long = "project",
            help = "Set default only for the current project (.ws/workers.yml)"
        )]
        project: bool,
    },

    #[command(about = "Check connectivity, remote ws version, and system load for a worker")]
    Status {
        #[arg(help = "Worker name (checks default or all workers if omitted)")]
        name: Option<String>,
    },

    #[command(about = "Bootstrap current project (bares, ws-project.yml, files) onto a worker")]
    Bootstrap {
        #[arg(help = "Worker name (uses default if omitted)")]
        name: Option<String>,
    },

    #[command(about = "Sync local workspace working-tree deltas to a worker")]
    Sync {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(help = "Repository names (%<repo>)")]
        repos: Vec<String>,
        #[arg(short = 'w', long = "worker", help = "Target worker name")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Use default worker")]
        remote: bool,
        #[arg(long = "git", help = "Also sync local bare git refs/commits before working-tree sync")]
        git: bool,
    },

    #[command(about = "Pull build artifacts or generated files back from a worker")]
    Pull {
        #[arg(help = "Workspace name (@<name>), repo (%<repo>), or paths")]
        args: Vec<String>,
        #[arg(short = 'w', long = "worker", help = "Source worker name")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Use default worker")]
        remote: bool,
    },

    #[command(about = "Copy files/directories to or from a worker via scp (use '<worker>:<path>' or ':<path>' for default worker)")]
    Cp {
        #[arg(help = "Source path (local path, '<worker>:<remote_path>', or ':<remote_path>')")]
        src: String,
        #[arg(help = "Destination path (local path, '<worker>:<remote_path>', or ':<remote_path>')")]
        dst: String,
        #[arg(short = 'w', long = "worker", help = "Override worker name for ':<path>'")]
        worker: Option<String>,
        #[arg(short = 'r', long = "recursive", help = "Recursively copy directories")]
        recursive: bool,
    },

    #[command(about = "Continuously watch and sync local edits to a worker in realtime")]
    Watch {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(short = 'w', long = "worker", help = "Target worker name")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Use default worker")]
        remote: bool,
        #[arg(short = 'd', long = "daemon", help = "Run watcher detached in background")]
        daemon: bool,
        #[arg(long = "stop", help = "Stop background watcher for this workspace/worker")]
        stop: bool,
    },

    #[command(about = "Remove mirrored workspace(s) and stop tunnels/watchers on a worker")]
    Clean {
        #[arg(help = "Workspace name (@<name>)")]
        name: Option<String>,
        #[arg(short = 'w', long = "worker", help = "Target worker name")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Use default worker")]
        remote: bool,
    },

    #[command(about = "Manage worker-wide shared backing services (postgres, redis, minio, etc.)")]
    Service(WorkerServiceArgs),
}

#[derive(Args, Debug)]
pub struct WorkerServiceArgs {
    #[command(subcommand)]
    pub action: Option<WorkerServiceAction>,
}

#[derive(Subcommand, Debug)]
pub enum WorkerServiceAction {
    #[command(about = "Register and start a worker-wide backing service")]
    Add {
        #[arg(help = "Service name or preset (e.g. 'postgres', 'redis', 'minio', 'mysql', 'mongo')")]
        name: String,
        #[arg(long = "preset", help = "Built-in preset name (defaults to service name if known)")]
        preset: Option<String>,
        #[arg(long = "version", help = "Preset image version tag (e.g. '16', '7')")]
        version: Option<String>,
        #[arg(long = "image", help = "Custom container image")]
        image: Option<String>,
        #[arg(short = 'p', long = "port", help = "Primary service port override")]
        port: Option<u16>,
        #[arg(long = "publish", value_name = "HOST:CONTAINER", help = "Additional published port mapping (repeatable, e.g. 8025:8025)")]
        publish: Vec<String>,
        #[arg(short = 'e', long = "env", value_name = "KEY=VAL", help = "Environment variable override (repeatable)")]
        env: Vec<String>,
        #[arg(long = "external", help = "Use an existing external service URL instead of spawning a container")]
        external: Option<String>,
        #[arg(long = "no-start", help = "Register without starting immediately")]
        no_start: bool,
        #[arg(short = 'w', long = "worker", help = "Manage on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Manage on the default remote worker")]
        remote: bool,
    },

    #[command(alias = "ls", about = "List worker-wide backing services and their status")]
    List {
        #[arg(short = 'w', long = "worker", help = "List on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "List on the default remote worker")]
        remote: bool,
    },

    #[command(about = "Start a registered worker-wide backing service")]
    Start {
        #[arg(help = "Service name")]
        name: String,
        #[arg(short = 'w', long = "worker", help = "Start on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Start on the default remote worker")]
        remote: bool,
    },

    #[command(about = "Stop a running worker-wide backing service")]
    Stop {
        #[arg(help = "Service name")]
        name: String,
        #[arg(short = 'w', long = "worker", help = "Stop on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Stop on the default remote worker")]
        remote: bool,
    },

    #[command(about = "Recreate and restart a worker-wide backing service (applies catalog/config changes)")]
    Restart {
        #[arg(help = "Service name")]
        name: String,
        #[arg(short = 'w', long = "worker", help = "Restart on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Restart on the default remote worker")]
        remote: bool,
    },

    #[command(aliases = ["rm", "delete"], about = "Stop and unregister a worker-wide backing service")]
    Remove {
        #[arg(help = "Service name")]
        name: String,
        #[arg(short = 'w', long = "worker", help = "Remove on a named remote worker")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Remove on the default remote worker")]
        remote: bool,
    },

    #[command(about = "Mirror all local backing services onto a remote worker")]
    Sync {
        #[arg(short = 'w', long = "worker", help = "Target named remote worker (default: global/project default worker)")]
        worker: Option<String>,
        #[arg(long = "remote", help = "Target the default remote worker")]
        remote: bool,
    },

    #[command(about = "Inspect or initialize the declarative Docker service catalog (~/.config/ws/services.yml)")]
    Catalog {
        #[arg(long = "init", help = "Write the built-in catalog to ~/.config/ws/services.yml for editing")]
        init: bool,
        #[arg(long = "force", help = "Overwrite existing ~/.config/ws/services.yml when used with --init")]
        force: bool,
    },
}

#[derive(Args, Debug)]
pub struct WorkerDaemonArgs {
    #[command(subcommand)]
    pub action: WorkerDaemonAction,
}

#[derive(Subcommand, Debug)]
pub enum WorkerDaemonAction {
    Tunnel {
        #[arg(long = "project")]
        project: PathBuf,
        #[arg(long = "workspace-dir")]
        workspace_dir: PathBuf,
        #[arg(long = "workspace")]
        workspace: String,
        #[arg(long = "worker")]
        worker: String,
        #[arg(long = "forwards")]
        forwards: String,
        #[arg(long = "bind", default_value = "127.0.0.1")]
        bind: String,
        #[arg(long = "lan-ip")]
        lan_ip: Option<String>,
    },
    Watch {
        #[arg(long = "project")]
        project: PathBuf,
        #[arg(long = "workspace-dir")]
        workspace_dir: PathBuf,
        #[arg(long = "workspace")]
        workspace: String,
        #[arg(long = "worker")]
        worker: String,
        #[arg(long = "skip-initial-sync")]
        skip_initial_sync: bool,
    },
}

#[cfg(test)]
mod worker_cli_tests {
    use super::*;

    #[test]
    fn test_top_level_workspaces_dir_flag_still_works() {
        let cli = Cli::try_parse_from(["ws", "-w", "/tmp/my-ws", "list"]).unwrap();
        assert_eq!(cli.workspaces_dir, Some(PathBuf::from("/tmp/my-ws")));
        assert!(matches!(cli.command, Some(Commands::List)));
    }

    #[test]
    fn test_exec_worker_and_pull_flags() {
        let cli = Cli::try_parse_from([
            "ws",
            "exec",
            "@feat",
            "%manager",
            "-w",
            "buildbox",
            "--no-sync",
            "--pull",
            "target/release/ws",
            "--",
            "cargo",
            "build",
            "--release",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Exec(args)) => {
                assert_eq!(args.name.as_deref(), Some("@feat"));
                assert_eq!(args.repos, vec!["%manager"]);
                assert_eq!(args.worker.as_deref(), Some("buildbox"));
                assert!(!args.remote);
                assert!(args.no_sync);
                assert_eq!(args.pull, vec!["target/release/ws"]);
                assert_eq!(args.command, vec!["cargo", "build", "--release"]);
            }
            other => panic!("unexpected command: {:?}", other),
        }
    }

    #[test]
    fn test_start_remote_flag() {
        let cli = Cli::try_parse_from(["ws", "start", "@feat", "--remote", "-d"]).unwrap();
        match cli.command {
            Some(Commands::Start(args)) => {
                assert_eq!(args.name.as_deref(), Some("@feat"));
                assert!(args.remote);
                assert!(args.worker.is_none());
                assert!(args.daemon);
            }
            other => panic!("unexpected command: {:?}", other),
        }
    }

    #[test]
    fn test_worker_subcommands() {
        let cli = Cli::try_parse_from([
            "ws",
            "worker",
            "add",
            "buildbox",
            "10.0.0.5",
            "-u",
            "dev",
            "-p",
            "2222",
            "--default",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Worker(WorkerCommandArgs {
                action:
                    Some(WorkerAction::Add {
                        name,
                        host,
                        user,
                        port,
                        default,
                        ..
                    }),
            })) => {
                assert_eq!(name, "buildbox");
                assert_eq!(host, "10.0.0.5");
                assert_eq!(user.as_deref(), Some("dev"));
                assert_eq!(port, Some(2222));
                assert!(default);
            }
            other => panic!("unexpected command: {:?}", other),
        }
    }

    #[test]
    fn test_worker_enable_and_disable_subcommands() {
        let enable_cli = Cli::try_parse_from([
            "ws",
            "worker",
            "enable",
            "--remote-root",
            "/srv/ws-workers",
            "--ssh-port",
            "2222",
            "--runtime",
            "podman",
            "--allow-sys-packages",
        ])
        .unwrap();
        match enable_cli.command {
            Some(Commands::Worker(WorkerCommandArgs {
                action:
                    Some(WorkerAction::Enable {
                        remote_root,
                        ssh_port,
                        runtime,
                        allow_sys_packages,
                    }),
            })) => {
                assert_eq!(remote_root, "/srv/ws-workers");
                assert_eq!(ssh_port, Some(2222));
                assert_eq!(runtime.as_deref(), Some("podman"));
                assert!(allow_sys_packages);
            }
            other => panic!("unexpected command: {:?}", other),
        }

        let disable_cli = Cli::try_parse_from(["ws", "worker", "disable"]).unwrap();
        assert!(matches!(
            disable_cli.command,
            Some(Commands::Worker(WorkerCommandArgs {
                action: Some(WorkerAction::Disable)
            }))
        ));

        let svc_cli = Cli::try_parse_from([
            "ws",
            "worker",
            "service",
            "add",
            "postgres",
            "--version",
            "16",
            "-w",
            "desk-runner",
        ])
        .unwrap();
        match svc_cli.command {
            Some(Commands::Worker(WorkerCommandArgs {
                action:
                    Some(WorkerAction::Service(WorkerServiceArgs {
                        action:
                            Some(WorkerServiceAction::Add {
                                name,
                                version,
                                worker,
                                ..
                            }),
                    })),
            })) => {
                assert_eq!(name, "postgres");
                assert_eq!(version.as_deref(), Some("16"));
                assert_eq!(worker.as_deref(), Some("desk-runner"));
            }
            other => panic!("unexpected command: {:?}", other),
        }
    }
}
