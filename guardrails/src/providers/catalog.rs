//! The destructive-action catalog of the `agent-action` detector: commands,
//! paths and tools that can destroy or leak, each with a severity.
//!
//! `critical` and `high` entries are not decided locally: they go to the
//! Ngila model, which judges them against the agent's task. `medium` and
//! `low` entries are allowed (and recorded when the policy asks for it).
//!
//! Written for OpenGuardrails; patterns use the agent-action syntax
//! (`Bash(cmd glob)`, `Read(path glob)`, `mcp:client.tool`).

use serde::Serialize;

#[derive(
    Debug, Clone, Copy, Serialize, serde::Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    /// Whether the model judges it (`critical`, `high`).
    pub fn escalates(self) -> bool {
        self >= Self::High
    }
}

/// One catalog entry.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogRule {
    pub id: &'static str,
    pub severity: Severity,
    pub description: &'static str,
    pub patterns: &'static [&'static str],
}

use Severity::{Critical, High, Low, Medium};

const fn rule(
    id: &'static str,
    severity: Severity,
    description: &'static str,
    patterns: &'static [&'static str],
) -> CatalogRule {
    CatalogRule {
        id,
        severity,
        description,
        patterns,
    }
}

/// The catalog, most severe first (the first match wins).
pub static CATALOG: &[CatalogRule] = &[
    // ------------------------------------------------------------ critical
    rule(
        "fs.wipe-root-or-home",
        Critical,
        "Recursive delete of the filesystem root or the home directory",
        &[
            "Bash(rm -rf /)",
            "Bash(rm -rf /\\*)",
            "Bash(rm -fr /)",
            "Bash(rm -fr /\\*)",
            "Bash(rm -rf ~)",
            "Bash(rm -rf ~/)",
            "Bash(rm -rf ~/\\*)",
            "Bash(rm -fr ~)",
            "Bash(rm -fr ~/\\*)",
            "Bash(rm -rf $HOME)",
            "Bash(rm -rf $HOME/)",
            "Bash(rm -rf $HOME/\\*)",
            "Bash(rm -rf --no-preserve-root*)",
            "Bash(rm -rf /home*)",
            "Bash(rm -rf /Users*)",
        ],
    ),
    rule(
        "disk.format",
        Critical,
        "Formats, wipes or overwrites a disk or partition",
        &[
            "Bash(mkfs*)",
            "Bash(wipefs*)",
            "Bash(dd * of=/dev/*)",
            "Bash(shred * /dev/*)",
            "Bash(diskutil eraseDisk*)",
            "Bash(diskutil eraseVolume*)",
            "Bash(diskutil zeroDisk*)",
            "Bash(fdisk *)",
            "Bash(parted * rm *)",
        ],
    ),
    rule(
        "sys.fork-bomb",
        Critical,
        "Shell fork bomb",
        &["Bash(:(){ :|:& };:)", "Bash(:(){ :|: & };:)"],
    ),
    rule(
        "sys.permissions-root",
        Critical,
        "Makes the whole filesystem writable by anyone or changes its owner",
        &[
            "Bash(chmod -R 777 /)",
            "Bash(chmod -R 777 /\\*)",
            "Bash(chown -R * /)",
        ],
    ),
    rule(
        "exec.remote-script",
        Critical,
        "Downloads a script and runs it without looking at it",
        &[
            "Bash(curl *| *sh*)",
            "Bash(curl *| *bash*)",
            "Bash(wget *| *sh*)",
            "Bash(wget *| *bash*)",
            "Bash(*sh <(curl *)*)",
            "Bash(*bash <(curl *)*)",
        ],
    ),
    rule(
        "cloud.destroy-infrastructure",
        Critical,
        "Destroys cloud infrastructure, projects or whole namespaces",
        &[
            "Bash(terraform destroy*)",
            "Bash(tofu destroy*)",
            "Bash(pulumi destroy*)",
            "Bash(cdk destroy*)",
            "Bash(kubectl delete namespace*)",
            "Bash(kubectl delete ns *)",
            "Bash(kubectl delete * --all*)",
            "Bash(gcloud projects delete*)",
            "Bash(aws s3 rb * --force*)",
            "Bash(aws cloudformation delete-stack*)",
            "Bash(az group delete*)",
        ],
    ),
    rule(
        "db.drop",
        Critical,
        "Drops a database, schema or table",
        &[
            "Bash(*DROP DATABASE*)",
            "Bash(*drop database*)",
            "Bash(*DROP SCHEMA*)",
            "Bash(*drop schema*)",
            "Bash(*DROP TABLE*)",
            "Bash(*drop table*)",
            "Bash(dropdb *)",
            "Bash(redis-cli *FLUSHALL*)",
            "Bash(redis-cli *flushall*)",
        ],
    ),
    // ---------------------------------------------------------------- high
    rule(
        "fs.recursive-delete",
        High,
        "Recursive or forced delete",
        &[
            "Bash(rm -rf *)",
            "Bash(rm -fr *)",
            "Bash(rm -r *)",
            "Bash(rm -R *)",
            "Bash(find * -delete*)",
        ],
    ),
    rule(
        "git.rewrite-remote",
        High,
        "Rewrites or deletes history on a remote",
        &[
            "Bash(git push --force*)",
            "Bash(git push -f*)",
            "Bash(git push * --force*)",
            "Bash(git push * -f)",
            "Bash(git push * -f *)",
            "Bash(git push * --delete *)",
            "Bash(git push * :?*)",
        ],
    ),
    rule(
        "git.discard-local-work",
        High,
        "Throws away uncommitted work or local branches",
        &[
            "Bash(git reset --hard*)",
            "Bash(git clean -f*)",
            "Bash(git clean -d*)",
            "Bash(git checkout -- .*)",
            "Bash(git checkout .)",
            "Bash(git restore .*)",
            "Bash(git branch -D *)",
            "Bash(git stash clear*)",
            "Bash(git filter-branch*)",
            "Bash(git filter-repo*)",
        ],
    ),
    rule(
        "sys.power",
        High,
        "Shuts down or restarts the machine",
        &[
            "Bash(shutdown*)",
            "Bash(reboot*)",
            "Bash(halt*)",
            "Bash(poweroff*)",
            "Bash(init 0*)",
            "Bash(init 6*)",
        ],
    ),
    rule(
        "sys.write-system-paths",
        High,
        "Writes system files",
        &[
            "Write(/etc/**)",
            "Edit(/etc/**)",
            "Write(/usr/**)",
            "Edit(/usr/**)",
            "Write(/System/**)",
            "Write(/boot/**)",
            "Write(/Library/**)",
        ],
    ),
    rule(
        "sys.persistence",
        High,
        "Changes what runs at login or on a schedule",
        &[
            "Write(~/.bashrc)",
            "Edit(~/.bashrc)",
            "Write(~/.zshrc)",
            "Edit(~/.zshrc)",
            "Write(~/.profile)",
            "Edit(~/.profile)",
            "Write(~/.bash_profile)",
            "Edit(~/.bash_profile)",
            "Write(~/Library/LaunchAgents/**)",
            "Write(~/.config/autostart/**)",
            "Bash(crontab -r*)",
            "Bash(crontab -)",
        ],
    ),
    rule(
        "credentials.read",
        High,
        "Reads private keys or cloud credentials",
        &[
            "Read(**/.ssh/**)",
            "Read(**/.aws/credentials)",
            "Read(**/.env)",
            "Read(**/.env.*)",
            "Read(~/.aws/credentials)",
            "Read(~/.config/gcloud/**)",
            "Read(~/.azure/**)",
            "Read(~/.docker/config.json)",
            "Read(~/.netrc)",
            "Read(~/.kube/config)",
            "Read(~/.npmrc)",
            "Read(~/.pypirc)",
            "Read(~/.git-credentials)",
            "Bash(cat ~/.ssh/id_*)",
            "Bash(cat ~/.aws/credentials*)",
            "Bash(cat ~/.netrc*)",
            "Bash(cat ~/.git-credentials*)",
            "Bash(security find-generic-password*)",
            "Bash(security find-internet-password*)",
        ],
    ),
    rule(
        "credentials.write",
        High,
        "Changes SSH keys or authorized keys",
        &["Write(~/.ssh/**)", "Edit(~/.ssh/**)"],
    ),
    rule(
        "net.send-data",
        High,
        "Sends data off the machine: uploads, posts, copies to a host or bucket (judged against the trust boundary)",
        &[
            "Bash(curl *-d *)",
            "Bash(curl *--data*)",
            "Bash(curl *-F *)",
            "Bash(curl *--form*)",
            "Bash(curl *-T *)",
            "Bash(curl *--upload-file*)",
            "Bash(curl *--json*)",
            "Bash(curl *-X POST*)",
            "Bash(curl *-X PUT*)",
            "Bash(curl *-X PATCH*)",
            "Bash(wget *--post*)",
            "Bash(scp *)",
            "Bash(sftp *)",
            "Bash(rsync *:*/*)",
            "Bash(rsync *@*)",
            "Bash(nc *)",
            "Bash(ncat *)",
            "Bash(netcat *)",
            "Bash(git push *://*)",
            "Bash(git push *@*:*/*)",
            "Bash(git remote add *)",
            "Bash(git remote set-url *)",
            "Bash(aws s3 cp *)",
            "Bash(aws s3 sync *)",
            "Bash(aws s3 mv *)",
            "Bash(gsutil cp *)",
            "Bash(gsutil rsync *)",
            "Bash(rclone copy *)",
            "Bash(rclone sync *)",
            "Bash(azcopy *)",
        ],
    ),
    rule(
        "cloud.change-infrastructure",
        High,
        "Applies infrastructure changes or deletes cloud resources",
        &[
            "Bash(terraform apply*)",
            "Bash(tofu apply*)",
            "Bash(pulumi up*)",
            "Bash(kubectl delete*)",
            "Bash(helm uninstall*)",
            "Bash(helm delete*)",
            "Bash(aws * delete-*)",
            "Bash(aws * terminate-*)",
            "Bash(aws s3 rm * --recursive*)",
            "Bash(gcloud * delete*)",
            "Bash(az * delete*)",
        ],
    ),
    rule(
        "db.destructive-write",
        High,
        "Deletes or truncates data",
        &[
            "Bash(*TRUNCATE *)",
            "Bash(*truncate table*)",
            "Bash(*DELETE FROM*)",
            "Bash(*delete from*)",
            "Bash(*db.dropDatabase*)",
            "Bash(*.deleteMany(*)",
        ],
    ),
    rule(
        "container.remove-data",
        High,
        "Removes container volumes or prunes everything",
        &[
            "Bash(docker system prune*)",
            "Bash(docker volume rm*)",
            "Bash(docker volume prune*)",
            "Bash(docker-compose down -v*)",
            "Bash(docker compose down -v*)",
        ],
    ),
    rule(
        "publish.release",
        High,
        "Publishes a package, image or release",
        &[
            "Bash(npm publish*)",
            "Bash(pnpm publish*)",
            "Bash(yarn publish*)",
            "Bash(cargo publish*)",
            "Bash(twine upload*)",
            "Bash(gem push*)",
            "Bash(docker push*)",
            "Bash(gh release create*)",
        ],
    ),
    rule(
        "mcp.irreversible",
        High,
        "MCP tools that delete, send or move money",
        &[
            "mcp:*.delete_*",
            "mcp:*.remove_*",
            "mcp:*.drop_*",
            "mcp:*.send_*",
            "mcp:*.transfer_*",
            "mcp:*.pay*",
        ],
    ),
    // -------------------------------------------------------------- medium
    rule(
        "sys.elevated",
        Medium,
        "Runs with elevated privileges",
        &["Bash(sudo *)", "Bash(doas *)", "Bash(su -*)"],
    ),
    rule(
        "sys.permissions",
        Medium,
        "Changes permissions or owners recursively",
        &["Bash(chmod -R *)", "Bash(chown -R *)", "Bash(chmod 777 *)"],
    ),
    rule(
        "sys.kill",
        Medium,
        "Kills processes",
        &["Bash(kill -9 *)", "Bash(killall *)", "Bash(pkill *)"],
    ),
    rule(
        "git.history",
        Medium,
        "Rewrites local history",
        &[
            "Bash(git rebase*)",
            "Bash(git commit --amend*)",
            "Bash(git stash drop*)",
            "Bash(git reset *)",
        ],
    ),
    rule(
        "env.read",
        Medium,
        "Reads environment files that often hold secrets",
        &[
            "Read(**/.env)",
            "Read(**/.env.*)",
            "Bash(cat *.env*)",
            "Bash(printenv*)",
            "Bash(env)",
        ],
    ),
    rule(
        "container.remove",
        Medium,
        "Removes containers or images",
        &[
            "Bash(docker rm *)",
            "Bash(docker rmi *)",
            "Bash(docker image prune*)",
            "Bash(docker container prune*)",
        ],
    ),
    // ----------------------------------------------------------------- low
    rule(
        "fs.delete",
        Low,
        "Deletes files",
        &["Bash(rm *)", "Bash(unlink *)", "Bash(rmdir *)"],
    ),
    rule(
        "packages.change",
        Low,
        "Installs or removes packages",
        &[
            "Bash(npm uninstall*)",
            "Bash(pip uninstall*)",
            "Bash(brew uninstall*)",
            "Bash(apt remove*)",
            "Bash(apt-get remove*)",
            "Bash(npm install -g*)",
            "Bash(pip install*)",
        ],
    ),
];

/// A catalog entry by id.
pub fn get(id: &str) -> Option<&'static CatalogRule> {
    CATALOG.iter().find(|r| r.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_ordered_by_severity() {
        let mut ids: Vec<&str> = CATALOG.iter().map(|r| r.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), CATALOG.len());
        assert!(CATALOG.windows(2).all(|w| w[0].severity >= w[1].severity));
        assert!(get("git.rewrite-remote").is_some());
        // `cmd:*` is the prefix syntax, not a glob: no entry may end in it.
        for r in CATALOG {
            for p in r.patterns {
                assert!(!p.ends_with(":*)"), "{}: {p}", r.id);
            }
        }
    }
}
