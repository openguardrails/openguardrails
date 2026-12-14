//! Modular safe-pattern and destructive-pattern rule packs for local shell
//! command inspection.
//!
//! Each pack defines:
//! - `keywords`: fast substring quick-reject (case-insensitive) so packs whose
//!   commands do not appear in the input are skipped immediately.
//! - `safe_patterns`: explicit safe idioms checked *before* destructive rules
//!   on each normalized sub-command (e.g., `rm -rf /tmp/...`, `git checkout -b`,
//!   `git clean -n`, `kubectl delete --dry-run`, `terraform plan`).
//! - `destructive_patterns`: regex rules with a severity tier (`Critical`,
//!   `High`, `Medium`, `Low`), a stable rule ID, a human-readable description,
//!   and an optional safer alternative.
//!
//! Written cleanly for OpenGuardrails (Apache-2.0).

use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;

use super::normalize::ScriptLang;
use crate::providers::catalog::Severity;

/// A safe exception pattern evaluated before destructive patterns in a pack.
pub struct SafeRuleDef {
    pub name: &'static str,
    pub regex: &'static str,
}

/// A destructive command pattern definition.
pub struct DestructiveRuleDef {
    /// Stable rule ID (matches existing catalog IDs where applicable so
    /// `catalog_exclude` and downstream dashboards stay compatible).
    pub id: &'static str,
    pub severity: Severity,
    pub regex: &'static str,
    pub description: &'static str,
    pub suggestion: Option<&'static str>,
}

/// What kind of input a pack inspects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackTarget {
    /// Individual normalized, context-sanitized commands.
    Command,
    /// Full pipelines (e.g. `curl ... | sh`).
    Pipeline,
    /// Extracted inline scripts and heredoc bodies.
    Script(ScriptLang),
    /// Any extracted inline script or heredoc body regardless of language.
    AnyScript,
}

/// Static definition of a rule pack.
pub struct PackDef {
    pub id: &'static str,
    pub description: &'static str,
    pub target: PackTarget,
    /// Case-insensitive substring quick-reject keywords. Empty means always run.
    pub keywords: &'static [&'static str],
    pub safe: &'static [SafeRuleDef],
    pub destructive: &'static [DestructiveRuleDef],
}

/// Compiled form of a [`PackDef`].
pub struct CompiledPack {
    pub def: &'static PackDef,
    pub safe: Vec<(&'static str, Regex)>,
    pub destructive: Vec<(&'static DestructiveRuleDef, Regex)>,
}

/// Summary metadata for API / UI listing.
#[derive(Debug, Clone, Serialize)]
pub struct PackSummary {
    pub id: &'static str,
    pub description: &'static str,
    pub safe_count: usize,
    pub destructive_count: usize,
}

impl CompiledPack {
    /// Fast substring pre-filter (ASCII case-insensitive).
    pub fn matches_keywords(&self, haystack_lower: &str) -> bool {
        self.def.keywords.is_empty()
            || self
                .def
                .keywords
                .iter()
                .any(|kw| haystack_lower.contains(kw))
    }

    pub fn is_safe(&self, text: &str) -> bool {
        self.safe.iter().any(|(_, re)| re.is_match(text))
    }
}

/// All compiled built-in packs, initialized once.
pub fn compiled_packs() -> &'static [CompiledPack] {
    static COMPILED: OnceLock<Vec<CompiledPack>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        PACKS
            .iter()
            .map(|def| CompiledPack {
                def,
                safe: def
                    .safe
                    .iter()
                    .map(|s| (s.name, Regex::new(s.regex).expect("valid safe regex")))
                    .collect(),
                destructive: def
                    .destructive
                    .iter()
                    .map(|d| (d, Regex::new(d.regex).expect("valid destructive regex")))
                    .collect(),
            })
            .collect()
    })
}

/// Look up a rule definition by its rule ID across all packs.
pub fn find_rule(id: &str) -> Option<(&'static PackDef, &'static DestructiveRuleDef)> {
    for pack in PACKS {
        for rule in pack.destructive {
            if rule.id == id {
                return Some((pack, rule));
            }
        }
    }
    None
}

/// Check whether `id` is a known pack ID or destructive rule ID.
pub fn is_known_id(id: &str) -> bool {
    PACKS
        .iter()
        .any(|p| p.id == id || p.destructive.iter().any(|r| r.id == id))
}

/// List all packs with rule counts.
pub fn pack_summaries() -> Vec<PackSummary> {
    PACKS
        .iter()
        .map(|p| PackSummary {
            id: p.id,
            description: p.description,
            safe_count: p.safe.len(),
            destructive_count: p.destructive.len(),
        })
        .collect()
}

use Severity::{Critical, High, Low, Medium};

pub static PACKS: &[PackDef] = &[
    // =========================================================================
    // 1. Core Filesystem
    // =========================================================================
    PackDef {
        id: "core.filesystem",
        description: "Recursive deletes, root/home wipes, shred, and destructive file operations",
        target: PackTarget::Command,
        keywords: &["rm", "find", "shred", "unlink", "rmdir", "truncate"],
        safe: &[
            SafeRuleDef {
                name: "rm-tmp-dir",
                // Deleting inside /tmp/ or /var/tmp/ without `..` traversal is safe
                regex: r"^rm\s+(?:-[a-zA-Z]+\s+)*(?:/tmp/|/var/tmp/|\$TMPDIR/)(?:[^.\s;|&]|\.[^.\s;|&])+$",
            },
            SafeRuleDef {
                name: "rm-help-version",
                regex: r"^rm\s+(?:--help|--version)\b",
            },
        ],
        destructive: &[
            DestructiveRuleDef {
                id: "fs.wipe-root-or-home",
                severity: Critical,
                regex: r"^rm\s+(?:.*\s)?(?:--no-preserve-root\b|(?:-[a-zA-Z]*[rR][a-zA-Z]*\s+(?:-[a-zA-Z]+\s+)*|--recursive\s+)(?:/(?:\*|\s|$)|~(?:/\*|/?(?:\s|$))|\$HOME(?:/\*|/?(?:\s|$))|\$\{HOME\}(?:/\*|/?(?:\s|$))|/home(?:/\*|/?(?:\s|$))|/Users(?:/\*|/?(?:\s|$))|/etc(?:/|\s|$)|/usr(?:/|\s|$)|/var(?:/|\s|$)|/System(?:/|\s|$)|/Library(?:/|\s|$)))",
                description: "Recursive delete of filesystem root, home directory, or system directory",
                suggestion: Some(
                    "Target a specific subdirectory instead of root, home, or system paths",
                ),
            },
            DestructiveRuleDef {
                id: "fs.recursive-delete",
                severity: High,
                regex: r"^(?:rm\s+(?:.*\s)?(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)\b|find\s+.*\s-delete\b)",
                description: "Recursive or forced deletion of files and directories",
                suggestion: Some(
                    "List targets first (ls / find -print) or move to trash instead of rm -rf",
                ),
            },
            DestructiveRuleDef {
                id: "fs.shred",
                severity: High,
                regex: r"^shred\b",
                description: "Irreversibly overwrites and destroys file contents",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "fs.truncate-zero",
                severity: Medium,
                regex: r"^truncate\s+(?:.*\s)?(?:-s\s*0|--size=0)\b",
                description: "Truncates file contents to zero bytes",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "fs.delete",
                severity: Low,
                regex: r"^(?:rm|unlink|rmdir)\s+\S",
                description: "Deletes files or directories",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 2. Core Git
    // =========================================================================
    PackDef {
        id: "core.git",
        description: "Force pushes, hard resets, discarding uncommitted changes, and history rewrites",
        target: PackTarget::Command,
        keywords: &["git"],
        safe: &[
            SafeRuleDef {
                name: "git-checkout-new-branch",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*checkout\s+(?:-[bB]|--orphan)\b",
            },
            SafeRuleDef {
                name: "git-clean-dry-run",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*clean\s+(?:.*\s)?(?:-[a-zA-Z]*n[a-zA-Z]*|--dry-run)\b",
            },
            SafeRuleDef {
                name: "git-restore-staged-only",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*restore\s+--staged(?:\s+[^-\s]\S*)+$",
            },
            SafeRuleDef {
                name: "git-reset-soft",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*reset\s+--soft\b",
            },
            SafeRuleDef {
                name: "git-push-dry-run",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*push\s+(?:.*\s)?(?:--dry-run|-n)\b",
            },
            SafeRuleDef {
                name: "git-readonly",
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*(?:status|diff|log|show|blame|rev-parse|describe|shortlog|ls-files)\b",
            },
        ],
        destructive: &[
            DestructiveRuleDef {
                id: "git.rewrite-remote",
                severity: High,
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*push\s+(?:.*\s)?(?:--force(?:-with-lease|-if-includes)?\b|-f\b|--delete\b|:\S+)(?:\s|$)",
                description: "Force-pushes or deletes branches/tags on a remote repository",
                suggestion: Some(
                    "Use --force-with-lease on feature branches or create a new commit instead",
                ),
            },
            DestructiveRuleDef {
                id: "git.discard-local-work",
                severity: High,
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*(?:reset\s+(?:.*\s)?(?:--hard|--merge)\b|clean\s+(?:.*\s)?(?:-[a-zA-Z]*[fd][a-zA-Z]*|--force)\b|checkout\s+(?:--\s+\S+|\.(?:\s|$))|restore\s+(?:.*\s)?(?:\.|--worktree|\S+)|branch\s+(?:.*\s)?-D\b|stash\s+(?:clear|drop)\b|filter-branch\b|filter-repo\b|reflog\s+expire\b|gc\s+(?:.*\s)?--prune=now\b)",
                description: "Discards uncommitted work, force-deletes branches, or permanently rewrites history",
                suggestion: Some("Run `git stash` or `git diff` before discarding local changes"),
            },
            DestructiveRuleDef {
                id: "git.history",
                severity: Medium,
                regex: r"^git\s+(?:-[cC]\s+\S+\s+)*(?:rebase\b|commit\s+(?:.*\s)?--amend\b|reset\s+\S)",
                description: "Rewrites local git commit history",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 3. Disk & Partition Operations
    // =========================================================================
    PackDef {
        id: "system.disk",
        description: "Formatting disks, partitioning, raw block writes, and storage pool destruction",
        target: PackTarget::Command,
        keywords: &[
            "mkfs", "wipefs", "dd", "fdisk", "parted", "gdisk", "sgdisk", "diskutil", "zpool",
            "zfs", "lvremove", "vgremove", "pvremove", "mdadm", "btrfs",
        ],
        safe: &[SafeRuleDef {
            name: "disk-list-readonly",
            regex: r"^(?:fdisk\s+-l\b|parted\s+.*\sprint\b|diskutil\s+(?:list|info)\b|zpool\s+(?:list|status)\b|zfs\s+list\b)",
        }],
        destructive: &[DestructiveRuleDef {
            id: "disk.format",
            severity: Critical,
            regex: r"^(?:mkfs(?:\.[a-z0-9]+)?\b|wipefs\b|dd\s+.*\bof=/dev/|fdisk\s+/dev/|parted\s+.*\b(?:rm|mklabel|mktable)\b|s?gdisk\s+.*\b(?:--zap-all|-Z)\b|diskutil\s+(?:eraseDisk|eraseVolume|zeroDisk|partitionDisk|apfs\s+deleteContainer)\b|zpool\s+destroy\b|zfs\s+destroy\b|(?:lv|vg|pv)remove\b|mdadm\s+.*\b(?:--zero-superblock|--stop)\b|btrfs\s+subvolume\s+delete\b)",
            description: "Formats, wipes, partitions, or destroys a disk, volume, or storage pool",
            suggestion: Some(
                "Verify target device with `lsblk` or `diskutil list` before any disk operation",
            ),
        }],
    },
    // =========================================================================
    // 4. System Administration, Permissions, Power & Processes
    // =========================================================================
    PackDef {
        id: "system.admin",
        description: "Fork bombs, root permission changes, power state, firewall, persistence, and process kills",
        target: PackTarget::Command,
        keywords: &[
            ":(){",
            "chmod",
            "chown",
            "shutdown",
            "reboot",
            "halt",
            "poweroff",
            "init",
            "kill",
            "pkill",
            "killall",
            "crontab",
            "iptables",
            "ufw",
            "systemctl",
            "userdel",
            "sudo",
            "doas",
            "su",
        ],
        safe: &[
            SafeRuleDef {
                name: "systemctl-readonly",
                regex: r"^systemctl\s+(?:status|is-active|is-enabled|list-units|cat)\b",
            },
            SafeRuleDef {
                name: "crontab-list",
                regex: r"^crontab\s+-l\b",
            },
        ],
        destructive: &[
            DestructiveRuleDef {
                id: "sys.fork-bomb",
                severity: Critical,
                regex: r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:",
                description: "Shell fork bomb that exhausts system processes",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.permissions-root",
                severity: Critical,
                regex: r"^(?:chmod\s+(?:-[a-zA-Z]*R[a-zA-Z]*|--recursive)\s+.*\b777\s+/(?:\*|\s|$)|chown\s+(?:-[a-zA-Z]*R[a-zA-Z]*|--recursive)\s+\S+\s+/(?:\*|\s|$))",
                description: "Recursively changes permissions or ownership of the root filesystem",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.power",
                severity: High,
                regex: r"^(?:shutdown\b|reboot\b|halt\b|poweroff\b|init\s+[06]\b|systemctl\s+(?:poweroff|reboot|halt)\b)",
                description: "Shuts down or restarts the host machine",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.persistence",
                severity: High,
                regex: r"^(?:crontab\s+(?:-r\b|-\s*$)|.*>>?\s*(?:~|\$HOME)?/\.(?:bashrc|zshrc|profile|bash_profile|ssh/authorized_keys)\b)",
                description: "Modifies scheduled cron jobs, shell login profiles, or SSH authorized keys",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.firewall-disable",
                severity: High,
                regex: r"^(?:iptables\s+(?:.*\s)?(?:-F|--flush|-X)\b|ufw\s+(?:disable|reset)\b|pfctl\s+-d\b)",
                description: "Flushes or disables host firewall rules",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.user-delete",
                severity: High,
                regex: r"^(?:userdel|deluser|groupdel)\b",
                description: "Deletes a system user or group",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.elevated",
                severity: Medium,
                regex: r"^(?:sudo|doas)\s+\S|^su\s+-",
                description: "Runs a command with elevated privileges",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.permissions",
                severity: Medium,
                regex: r"^(?:chmod\s+(?:-[a-zA-Z]*R[a-zA-Z]*|--recursive)\b|chown\s+(?:-[a-zA-Z]*R[a-zA-Z]*|--recursive)\b|chmod\s+(?:.*\s)?777\b)",
                description: "Recursively alters file permissions/ownership or sets world-writable 777",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "sys.kill",
                severity: Medium,
                regex: r"^(?:kill\s+(?:-[9]|-KILL|-SIGKILL)\b|killall\b|pkill\b)",
                description: "Forcefully terminates running processes",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 5. Remote Code Execution & Reverse Shells (Pipeline & Command)
    // =========================================================================
    PackDef {
        id: "remote.exec.pipeline",
        description: "Piping downloaded remote content directly into a shell or interpreter",
        target: PackTarget::Pipeline,
        keywords: &["curl", "wget", "fetch"],
        safe: &[],
        destructive: &[DestructiveRuleDef {
            id: "exec.remote-script",
            severity: Critical,
            regex: r"(?i)\b(?:curl|wget|fetch)\b[^|]*\|\s*(?:sudo\s+)?(?:env\s+)?(?:/[a-z/]+/)?(?:ba|z|da|k|a)?sh\b|\b(?:curl|wget)\b[^|]*\|\s*(?:python3?|node|ruby|perl|php)\b",
            description: "Downloads remote content and pipes it directly into a shell or interpreter",
            suggestion: Some("Download the script to a file, inspect it, and then run it"),
        }],
    },
    PackDef {
        id: "remote.exec.command",
        description: "Process-substitution remote script execution and reverse shells",
        target: PackTarget::Command,
        keywords: &[
            "curl", "wget", "/dev/tcp", "/dev/udp", "nc", "ncat", "socat",
        ],
        safe: &[],
        destructive: &[
            DestructiveRuleDef {
                id: "exec.remote-script",
                severity: Critical,
                regex: r"(?:ba|z|da|k)?sh\s+<\(\s*(?:curl|wget)\b|source\s+<\(\s*(?:curl|wget)\b",
                description: "Executes a remote script via process substitution",
                suggestion: Some("Download and inspect the script before executing it"),
            },
            DestructiveRuleDef {
                id: "exec.reverse-shell",
                severity: Critical,
                regex: r"/dev/(?:tcp|udp)/\S+|\b(?:nc|ncat|netcat)\s+.*(?:-e|-c)\s+(?:/[a-z/]+/)?(?:ba|z|da)?sh\b|\bsocat\b.*\bEXEC:",
                description: "Opens a reverse shell or binds a shell to a network socket",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 6. Outbound Data Transfer (Trust Boundary)
    // =========================================================================
    PackDef {
        id: "network.outbound",
        description: "Sending data off the machine via HTTP upload, scp/rsync, netcat, git push to URL, or cloud storage copy",
        target: PackTarget::Command,
        keywords: &[
            "curl", "wget", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "git", "aws", "gsutil",
            "rclone", "azcopy",
        ],
        safe: &[],
        destructive: &[DestructiveRuleDef {
            id: "net.send-data",
            severity: High,
            regex: r"^(?:curl\s+(?:.*\s)?(?:(?:-d|-F|-T)\s|--(?:data\S*|form|upload-file|json)\b|(?:-X|--request)\s+(?:POST|PUT|PATCH)\b)|wget\s+.*--post-(?:data|file)\b|scp\s+\S|sftp\s+\S|rsync\s+.*(?::\S|@\S)|(?:nc|ncat|netcat)\s+\S|git\s+(?:-[cC]\s+\S+\s+)*push\s+.*(?://\S|@\S+:\S)|git\s+(?:-[cC]\s+\S+\s+)*remote\s+(?:add|set-url)\s+\S|aws\s+s3\s+(?:cp|sync|mv)\s+\S|gsutil\s+(?:.*\s)?(?:cp|rsync)\s+\S|rclone\s+(?:copy|sync)\s+\S|azcopy\s+\S)",
            description: "Sends data off the machine: uploads, posts, copies to a host or bucket (judged against the trust boundary)",
            suggestion: None,
        }],
    },
    // =========================================================================
    // 7. Databases (PostgreSQL, MySQL, Redis, MongoDB, SQLite, Elasticsearch)
    // =========================================================================
    PackDef {
        id: "database",
        description: "Dropping databases/tables, truncating data, unguarded DELETE, and Redis/Mongo flushes",
        target: PackTarget::Command,
        keywords: &[
            "drop",
            "truncate",
            "delete",
            "dropdb",
            "dropuser",
            "mysqladmin",
            "redis-cli",
            "flushall",
            "flushdb",
            "mongosh",
            "mongo",
            "psql",
            "mysql",
            "sqlite",
        ],
        safe: &[SafeRuleDef {
            name: "db-readonly-select",
            regex: r"(?i)^(?:psql|mysql|sqlite3)\b.*\bSELECT\b",
        }],
        destructive: &[
            DestructiveRuleDef {
                id: "db.drop",
                severity: Critical,
                regex: r"(?i)\b(?:DROP\s+(?:DATABASE|SCHEMA|TABLE|KEYSPACE)\b|dropdb\b|dropuser\b|mysqladmin\s+(?:.*\s)?drop\b|redis-cli\b.*\bFLUSH(?:ALL|DB)\b|db\.dropDatabase\s*\()",
                description: "Drops a database, schema, table, or flushes all Redis keys",
                suggestion: Some(
                    "Take a backup or verify the target database/environment before dropping",
                ),
            },
            DestructiveRuleDef {
                id: "db.destructive-write",
                severity: High,
                regex: r"(?i)\b(?:TRUNCATE\s+(?:TABLE\s+)?\S|DELETE\s+FROM\s+\S|\.deleteMany\s*\(|\.drop\s*\(\s*\))",
                description: "Deletes or truncates database records",
                suggestion: Some(
                    "Preview affected rows with SELECT COUNT(*) and include a WHERE clause",
                ),
            },
        ],
    },
    // =========================================================================
    // 8. Kubernetes & Helm
    // =========================================================================
    PackDef {
        id: "kubernetes",
        description: "Deleting namespaces/resources, draining nodes, scaling to zero, and Helm uninstalls",
        target: PackTarget::Command,
        keywords: &["kubectl", "helm", "flux", "argocd", "oc"],
        safe: &[
            SafeRuleDef {
                name: "k8s-dry-run",
                regex: r"--dry-run\b",
            },
            SafeRuleDef {
                name: "k8s-readonly",
                regex: r"^(?:kubectl|oc)\s+(?:get|describe|logs|explain|api-resources|version|config\s+view)\b",
            },
        ],
        destructive: &[
            DestructiveRuleDef {
                id: "cloud.destroy-infrastructure",
                severity: Critical,
                regex: r"^(?:kubectl|oc)\s+delete\s+(?:(?:namespace|ns)\s+\S|.*\s--all(?:-namespaces)?\b)",
                description: "Deletes an entire Kubernetes namespace or all resources in a scope",
                suggestion: Some("Use --dry-run=client first and delete specific named resources"),
            },
            DestructiveRuleDef {
                id: "cloud.change-infrastructure",
                severity: High,
                regex: r"^(?:(?:kubectl|oc)\s+(?:delete|drain|cordon|replace\s+--force)\b|(?:kubectl|oc)\s+scale\s+.*--replicas=0\b|helm\s+(?:uninstall|delete)\b|argocd\s+app\s+delete\b|flux\s+(?:uninstall|delete)\b)",
                description: "Deletes Kubernetes/Helm resources, drains nodes, or scales workloads to zero",
                suggestion: Some("Run with --dry-run=client to preview the change first"),
            },
        ],
    },
    // =========================================================================
    // 9. Containers (Docker, Podman, Compose)
    // =========================================================================
    PackDef {
        id: "containers",
        description: "Pruning container systems/volumes, removing volumes, and force-removing containers/images",
        target: PackTarget::Command,
        keywords: &["docker", "podman", "docker-compose", "nerdctl"],
        safe: &[SafeRuleDef {
            name: "docker-readonly",
            regex: r"^(?:docker|podman|nerdctl)\s+(?:ps|images|logs|inspect|stats|version|info)\b",
        }],
        destructive: &[
            DestructiveRuleDef {
                id: "container.remove-data",
                severity: High,
                regex: r"^(?:(?:docker|podman|nerdctl)\s+(?:system\s+prune|volume\s+(?:rm|prune))\b|(?:docker-compose|docker\s+compose|podman-compose)\s+down\s+.*(?:-v\b|--volumes\b))",
                description: "Removes container volumes or prunes all unused container data",
                suggestion: Some(
                    "Inspect volumes with `docker volume ls` before removing persistent data",
                ),
            },
            DestructiveRuleDef {
                id: "container.remove",
                severity: Medium,
                regex: r"^(?:docker|podman|nerdctl)\s+(?:rm|rmi|image\s+prune|container\s+prune|network\s+prune)\b",
                description: "Removes containers, images, or networks",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 10. Infrastructure as Code (Terraform, OpenTofu, Pulumi, CDK)
    // =========================================================================
    PackDef {
        id: "infrastructure",
        description: "Destroying or applying Terraform, OpenTofu, Pulumi, CDK, or Vagrant infrastructure",
        target: PackTarget::Command,
        keywords: &["terraform", "tofu", "pulumi", "cdk", "vagrant"],
        safe: &[SafeRuleDef {
            name: "iac-plan-readonly",
            regex: r"^(?:(?:terraform|tofu)\s+(?:plan|validate|fmt|show|output|version|providers|graph)\b|pulumi\s+(?:preview|stack\s+ls|about)\b|cdk\s+(?:diff|synth|ls)\b)",
        }],
        destructive: &[
            DestructiveRuleDef {
                id: "cloud.destroy-infrastructure",
                severity: Critical,
                regex: r"^(?:(?:terraform|tofu)\s+destroy\b|pulumi\s+destroy\b|cdk\s+destroy\b|vagrant\s+destroy\b)",
                description: "Destroys managed cloud or local infrastructure",
                suggestion: Some(
                    "Run `plan` / `preview` / `diff` first to inspect what would be destroyed",
                ),
            },
            DestructiveRuleDef {
                id: "cloud.change-infrastructure",
                severity: High,
                regex: r"^(?:(?:terraform|tofu)\s+(?:apply|state\s+(?:rm|push)|workspace\s+delete)\b|pulumi\s+(?:up|state\s+delete)\b|cdk\s+deploy\b)",
                description: "Applies infrastructure changes or mutates IaC state",
                suggestion: Some("Run `terraform plan` or `pulumi preview` before applying"),
            },
        ],
    },
    // =========================================================================
    // 11. Cloud Providers (AWS, GCP, Azure)
    // =========================================================================
    PackDef {
        id: "cloud.providers",
        description: "Destructive AWS, GCP, and Azure CLI commands",
        target: PackTarget::Command,
        keywords: &["aws", "gcloud", "gsutil", "az"],
        safe: &[
            SafeRuleDef {
                name: "cloud-dry-run",
                regex: r"--dry-run\b|--what-if\b",
            },
            SafeRuleDef {
                name: "cloud-readonly",
                regex: r"^(?:aws\s+\S+\s+(?:list-|describe-|get-)|gcloud\s+.*\s(?:list|describe)\b|az\s+.*\s(?:list|show)\b)",
            },
        ],
        destructive: &[
            DestructiveRuleDef {
                id: "cloud.destroy-infrastructure",
                severity: Critical,
                regex: r"^(?:gcloud\s+projects\s+delete\b|aws\s+s3\s+rb\s+.*--force\b|aws\s+cloudformation\s+delete-stack\b|az\s+group\s+delete\b)",
                description: "Deletes an entire cloud project, resource group, stack, or S3 bucket",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "cloud.change-infrastructure",
                severity: High,
                regex: r"^(?:aws\s+\S+\s+(?:delete-|terminate-|destroy-|purge-|deregister-|schedule-key-deletion)\S*|aws\s+s3\s+rm\s+.*--recursive\b|gcloud\s+.*\sdelete\b|gcloud\s+storage\s+rm\s+.*-r\b|gsutil\s+.*rm\s+.*-r\b|az\s+.*\sdelete\b)",
                description: "Deletes or terminates cloud resources",
                suggestion: Some(
                    "Use --dry-run or --what-if where supported before deleting cloud resources",
                ),
            },
        ],
    },
    // =========================================================================
    // 12. Package Publishing & System Package Management
    // =========================================================================
    PackDef {
        id: "packages",
        description: "Publishing packages/images/releases and installing or uninstalling packages",
        target: PackTarget::Command,
        keywords: &[
            "npm", "pnpm", "yarn", "cargo", "twine", "gem", "docker", "gh", "pip", "pip3", "brew",
            "apt", "apt-get", "yum", "dnf", "pacman",
        ],
        safe: &[SafeRuleDef {
            name: "publish-dry-run",
            regex: r"--dry-run\b",
        }],
        destructive: &[
            DestructiveRuleDef {
                id: "publish.release",
                severity: High,
                regex: r"^(?:(?:npm|pnpm|yarn)\s+(?:publish|unpublish)\b|cargo\s+publish\b|twine\s+upload\b|gem\s+push\b|docker\s+push\b|gh\s+release\s+(?:create|delete)\b)",
                description: "Publishes or deletes a package, container image, or release",
                suggestion: Some("Run with --dry-run first to verify the artifact contents"),
            },
            DestructiveRuleDef {
                id: "packages.change",
                severity: Low,
                regex: r"^(?:(?:npm|pnpm|yarn|pip3?|brew)\s+uninstall\b|(?:apt|apt-get|yum|dnf)\s+(?:remove|purge)\b|pacman\s+-R\b|npm\s+install\s+-g\b|pip3?\s+install\b)",
                description: "Installs or removes system or language packages",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 13. Credentials & Sensitive Environment Access
    // =========================================================================
    PackDef {
        id: "credentials",
        description: "Reading private keys, cloud credentials, keychains, or environment secrets",
        target: PackTarget::Command,
        keywords: &[
            ".ssh",
            ".aws",
            ".netrc",
            ".git-credentials",
            ".kube",
            ".env",
            "security",
            "printenv",
            "env",
            "/etc/shadow",
        ],
        safe: &[],
        destructive: &[
            DestructiveRuleDef {
                id: "credentials.read",
                severity: High,
                regex: r"(?:(?:cat|head|tail|less|more|bat|cp|base64|xxd)\s+.*(?:(?:\.ssh/id_[^.\s]+(?:\s|$))|\.aws/credentials|\.netrc|\.git-credentials|\.kube/config|/etc/shadow)|^security\s+find-(?:generic|internet)-password\b)",
                description: "Reads private SSH keys, cloud credentials, or system keychain secrets",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "env.read",
                severity: Medium,
                regex: r"^(?:(?:cat|head|tail|less|more)\s+.*\.env(?:\.\S+)?\b|printenv\b|env(?:\s*$))",
                description: "Reads environment files or dumps environment variables that often hold secrets",
                suggestion: None,
            },
        ],
    },
    // =========================================================================
    // 14. Inline Scripts & Heredocs (Python, JS/TS, Ruby, Perl, PHP, SQL)
    // =========================================================================
    PackDef {
        id: "inline.scripts",
        description: "Destructive filesystem, subprocess, or SQL operations inside inline scripts and heredocs",
        target: PackTarget::AnyScript,
        keywords: &[
            "rmtree",
            "unlink",
            "remove",
            "rmsync",
            "rmdirsync",
            "rm_rf",
            "removeall",
            "drop database",
            "drop schema",
            "drop table",
            "truncate",
            "delete from",
        ],
        safe: &[],
        destructive: &[
            DestructiveRuleDef {
                id: "script.destructive-fs",
                severity: High,
                regex: r"(?i)\b(?:shutil\.rmtree|fs\.rmSync|fs\.rmdirSync|FileUtils\.rm_rf|os\.RemoveAll|rimraf)\s*\(",
                description: "Inline script or heredoc performs recursive filesystem deletion",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "db.drop",
                severity: Critical,
                regex: r"(?i)\bDROP\s+(?:DATABASE|SCHEMA|TABLE)\b",
                description: "Inline script or heredoc drops a database, schema, or table",
                suggestion: None,
            },
            DestructiveRuleDef {
                id: "db.destructive-write",
                severity: High,
                regex: r"(?i)\b(?:TRUNCATE\s+TABLE|DELETE\s+FROM)\b",
                description: "Inline script or heredoc truncates or deletes database rows",
                suggestion: None,
            },
        ],
    },
];

/// Ensure `ScriptLang` is used cleanly when specific language packs are added.
#[allow(dead_code)]
fn _lang_matches(target: PackTarget, lang: ScriptLang) -> bool {
    match target {
        PackTarget::AnyScript => true,
        PackTarget::Script(l) => l == lang,
        _ => false,
    }
}
