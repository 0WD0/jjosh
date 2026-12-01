// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::io::Write as _;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use jj_lib::config::ConfigNamePathBuf;
use jj_lib::content_hash::ContentHash;
use jj_lib::content_hash::blake2b_hash;
use jj_lib::hex_util;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use serde::Serialize;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::print_snapshot_stats;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::commands::status::write_status;
use crate::ui::Ui;

/// Snapshot the working copy if needed
///
/// Snapshots the working copy and updates the working-copy commit if the
/// working copy has changed since the last snapshot. Since almost every command
/// snapshots the working copy, there is very little reason to run this command
/// as a human; it is mostly meant for scripts.
///
/// Use `--json` to read the resulting operation ID and untracked paths from
/// the same scan. Repository paths are relative to the workspace root.
///
/// ### Example of programmatic snapshotting
///
/// Consider the following:
///
/// ```bash
/// $ echo content > new-file.txt
/// # At this point, `jj` does not know about `new-file.txt`.
/// $ ./my-script-that-runs-jj-commands
/// # Since the script ran `jj` commands, the changes to `new-file.txt` have
/// # been snapshotted in an operation, which you can see with:
/// $ jj operation log --patch
/// ```
///
/// If `my-script-that-runs-jj-commands` has a "sandwich" of `jj util snapshot`
/// at the beginning and end of the script, then the operation that captures
/// `new-file.txt` will be distinct from the operations created by the `jj`
/// commands in that script. In addition, the `jj operation log --patch` that
/// you ran on the command-line after the script would also have its own
/// operation if needed. However, without `jj util snapshot`, these operations
/// will be mixed together in the operation log. If this is important to you,
/// then `jj util snapshot` is useful here to explicitly trigger a snapshot.
///
/// ### Checking if the operation ID changed
///
/// If you want to compare "before and after" operation IDs, it may be better to
/// use `jj operation log --no-graph --limit 1 -T id` to query for operation
/// information, which you can store in a variable in a script. You can then
/// compare these values as needed to figure out if anything changed during a
/// `jj` command, such as:
///
/// ```bash
/// start_op_id="$(jj op log -G -n 1 -T id)"
/// jj git fetch || exit
/// fetch_op_id="$(jj op log -G -n 1 -T id)"
/// if [[ "${start_op_id}" == "${fetch_op_id}" ]]; then
///   # Nothing was fetched.
///   exit 0
/// fi
/// jj rebase -r 'mutable()' -o 'trunk()'
/// rebase_op_id="$(jj op log -G -n 1 -T id)"
/// if [[ "${fetch_op_id}" == "${rebase_op_id}" ]]; then
///   # Nothing was rebased.
///   exit 0
/// fi
/// echo "Fetched and rebased!"
/// ```
///
#[derive(clap::Args, Clone, Debug)]
#[command(verbatim_doc_comment)]
pub struct UtilSnapshotArgs {
    /// Print the operation ID, view fingerprint and untracked paths as JSON
    #[arg(long)]
    json: bool,

    /// Include native status text; `--status=<PREVIOUS_TOKEN>` omits it on a match
    #[arg(
        long,
        requires = "json",
        require_equals = true,
        value_name = "PREVIOUS_TOKEN"
    )]
    status: Option<Option<String>>,

    /// For a full commit or change ID outside the working copy's descendants,
    /// return the recorded operation without scanning the filesystem
    #[arg(long, requires = "json", conflicts_with = "status", value_name = "ID")]
    for_revision: Option<RevisionArg>,
}

#[derive(Serialize)]
struct Snapshot {
    operation_id: String,
    view_id: String,
    untracked_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
}

fn fingerprint(value: &impl ContentHash) -> String {
    hex_util::encode_hex(blake2b_hash(value).as_ref())
}

async fn revision_needs_snapshot(
    ui: &Ui,
    recorded: &WorkspaceCommandHelper,
    revision: &RevisionArg,
) -> Result<bool, CommandError> {
    // Resolve at this operation. A change ID can diverge or identify the
    // working copy itself. Snapshotting can also rebase its descendants.
    if let Some(wc_id) = recorded.get_wc_commit_id()
        && let Ok(expression) = recorded.parse_revset(ui, revision)
        && let Ok(revs) = expression.evaluate().await
    {
        // Both IDs come from the index; no commit objects or trees are needed.
        let ids: Vec<_> = revs.commit_change_ids().take(2).try_collect().await?;
        if let [(commit, change)] = ids.as_slice()
            && (commit.hex() == revision.as_ref() || change.reverse_hex() == revision.as_ref())
        {
            return Ok(recorded.repo().index().is_ancestor(wc_id, commit).await?);
        }
    }
    Ok(true)
}

pub async fn cmd_util_snapshot(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &UtilSnapshotArgs,
) -> Result<(), CommandError> {
    let (workspace_command, stats, was_snapshot_taken) = if let Some(revision) = &args.for_revision
    {
        command
            .workspace_helper_with_stats_if(ui, async |recorded| {
                revision_needs_snapshot(ui, recorded, revision).await
            })
            .await?
    } else {
        command.workspace_helper_with_stats(ui).await?
    };
    print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;
    if args.json {
        let operation_id = workspace_command.repo().op_id().hex();
        // Scope cached views to this workspace, project and effective settings.
        // Expose only a digest of config, which can include private values.
        let settings = workspace_command
            .settings()
            .config()
            .get_table(ConfigNamePathBuf::root())?;
        let view_id = fingerprint(&(
            toml_edit::DocumentMut::from(settings).to_string(),
            (
                command.cwd().as_os_str().as_encoded_bytes().to_vec(),
                workspace_command
                    .env()
                    .workspace_root()
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec(),
            ),
            workspace_command.workspace_name().as_str().to_owned(),
            (
                workspace_command.env().project().map(|p| p.name.clone()),
                ui.color(),
                ui.term_width() as u64,
            ),
        ));
        let paths: Vec<_> = stats
            .untracked_paths
            .keys()
            .map(|p| p.as_internal_file_string().to_owned())
            .collect();
        let identity = (operation_id, view_id, paths);
        let status_token = args.status.as_ref().map(|_| fingerprint(&identity));
        let (operation_id, view_id, untracked_paths) = identity;
        let mut result = Snapshot {
            operation_id,
            view_id,
            untracked_paths,
            status_token,
            status: None,
        };
        if let Some(previous) = &args.status
            && previous != &result.status_token
        {
            let mut bytes = vec![];
            write_status(
                ui,
                &workspace_command,
                stats,
                &[],
                ui.new_formatter(&mut bytes).as_mut(),
            )
            .await?;
            result.status = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
        serde_json::to_writer(ui.stdout(), &result).map_err(user_error)?;
        writeln!(ui.stdout())?;
    } else if was_snapshot_taken {
        writeln!(ui.status(), "Snapshot complete.")?;
    } else {
        writeln!(ui.status(), "No snapshot needed.")?;
    }

    Ok(())
}
