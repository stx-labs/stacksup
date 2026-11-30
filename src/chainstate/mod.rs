//! `stacksup chainstate`. Operations on the stack's on-disk state.
//! More subcommands (snapshot, restore, ...) will land here.

pub mod download;

use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use colored::Colorize;

use crate::config::{Deployment, ServiceMode};

/// One service's view of the chain: (stacks height, bitcoin height).
struct Tip {
    service: &'static str,
    source: String,
    stacks: Option<u64>,
    bitcoin: Option<u64>,
    note: Option<String>,
}

/// `stacksup chainstate status`. Compare every enabled service's chain tip.
///
/// Works whether the stack is running or stopped, with different coverage: the node's tips are read
/// straight from its sqlite files (safe read-only even while the node writes), while the API's tip
/// lives in Postgres and bitcoind's in LevelDB, those two are only checkable while running.
pub fn status(deployment: &Deployment, data_dir: &Path) -> Result<()> {
    let running = crate::utils::docker::running_services(data_dir).unwrap_or_default();
    let mut tips: Vec<Tip> = Vec::new();

    if deployment.stacks_node.mode == ServiceMode::Enabled {
        tips.push(node_tip(deployment, data_dir));
    }
    if deployment.bitcoind.mode == ServiceMode::Enabled {
        tips.push(bitcoind_tip(
            deployment,
            data_dir,
            running.iter().any(|s| s == "bitcoind"),
        ));
    }
    if deployment.stacks_api.mode == ServiceMode::Enabled {
        tips.push(api_tip(
            deployment,
            data_dir,
            running.iter().any(|s| s == "postgres"),
        ));
    }

    if tips.is_empty() {
        bail!("no enabled services hold chainstate, nothing to check");
    }

    println!(
        "{:<14} {:>14} {:>15}  source",
        "service", "stacks height", "bitcoin height"
    );
    for t in &tips {
        let fmt = |v: Option<u64>| v.map_or("-".to_string(), |h| h.to_string());
        println!(
            "{:<14} {:>14} {:>15}  {}",
            t.service,
            fmt(t.stacks),
            fmt(t.bitcoin),
            t.source
        );
        if let Some(note) = &t.note {
            println!("{:<14} {}", "", note.yellow());
        }
    }

    // Verdict: what matters is the stacks height of the node vs the API, and crucially WHICH ONE is
    // ahead, the failure modes are asymmetric.
    let node_stacks = tips
        .iter()
        .find(|t| t.service == "stacks-node")
        .and_then(|t| t.stacks);
    let api_stacks = tips
        .iter()
        .find(|t| t.service == "stacks-api")
        .and_then(|t| t.stacks);

    println!();
    match (node_stacks, api_stacks) {
        (Some(node), Some(api)) if node == api => {
            println!(
                "{}",
                format!("✓ stacks-node and stacks-api agree on the stacks chain tip ({node})")
                    .green()
            );
        }
        (Some(node), Some(api)) if node < api => {
            let warning = format!(
                "⚠ stacks-node ({node}) is BEHIND stacks-api ({api}).\n  \
                 This is recoverable: as the node syncs it will reach height {api} and\n  \
                 the API will follow along normally from there. No action needed,\n  \
                 let the node catch up."
            );
            println!("{}", warning.yellow());
        }
        (Some(node), Some(api)) => {
            let error = format!(
                "✗ stacks-node ({node}) is AHEAD of stacks-api ({api}).\n  \
                 This is NOT recoverable: the node has already processed blocks the API\n  \
                 never received events for, and it will not re-send them. The API's\n  \
                 database is permanently missing those blocks.\n  \
                 Fix: `stacksup stop && stacksup chainstate wipe && stacksup start` to re-sync\n  \
                 from genesis, or restore a consistent snapshot."
            );
            println!("{}", error.red());
            bail!("chainstate is inconsistent");
        }
        _ => {
            println!("Not enough readable tips to compare, need both the stacks-node and");
            println!("stacks-api heights (start the stack for full coverage).");
        }
    }
    Ok(())
}

/// `StacksEpochId::Epoch30` in stacks-core: from this epoch on, the canonical Stacks tip lives in
/// `stacks_chain_tips_by_burn_view` instead of the burn snapshot itself.
const EPOCH_30: i64 = 0x03000;

/// How far back through parent sortitions to look for a recorded Nakamoto tip before giving up.
/// Same bound as stacks-core's `STACKS_TIPS_BY_BURN_VIEW_SEARCH_DEPTH`; in practice the tip is
/// found at the canonical burn tip or a few sortitions back.
const TIP_SEARCH_DEPTH: usize = 4200;

/// The node's canonical (bitcoin height, stacks height), read the same way stacks-core does it
/// (`SortitionDB::get_canonical_stacks_chain_tip_hash_and_height`), so it matches the node's RPC
/// and ignores fork blocks that are on disk but not canonical. Every lookup is keyed on an index
/// in the (small) sortition DB; the ~60 GB headers DB is never opened.
fn canonical_tips(conn: &rusqlite::Connection) -> rusqlite::Result<(u64, Option<u64>)> {
    use rusqlite::OptionalExtension;

    // Canonical burn tip, with stacks-core's tie-break.
    let (burn_tip, btc, epoch2_stx): (String, u64, u64) = conn.query_row(
        "SELECT sortition_id, block_height, canonical_stacks_tip_height FROM snapshots \
         WHERE pox_valid = 1 ORDER BY block_height DESC, burn_header_hash ASC LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let epoch: i64 = conn.query_row(
        "SELECT epoch_id FROM epochs WHERE start_block_height <= ?1 AND ?1 < end_block_height \
         LIMIT 1",
        [btc],
        |row| row.get(0),
    )?;
    if epoch < EPOCH_30 {
        // Epoch 2.x: one stacks block per burn block, so the snapshot's own tip is current.
        return Ok((btc, Some(epoch2_stx)));
    }

    // Nakamoto: the highest tip recorded for the burn tip's sortition, walking back through parent
    // sortitions if none was recorded there yet (e.g. a burn block with no new stacks blocks).
    // Same two passes as stacks-core's `get_canonical_nakamoto_tip_hash_and_height_and_burn_view`:
    // a bounded walk over `stacks_chain_tips_by_burn_view`, then, if that comes up empty (a node
    // migrated to sortition schema 11 that hasn't recorded a new-style tip yet), an unbounded walk
    // over the legacy `stacks_chain_tips` from the burn tip again. Reaching a sortition with no
    // parent ends either walk with no tip, as upstream.
    let tip_at = |table: &str, start: &str, depth: Option<usize>| -> rusqlite::Result<Walk> {
        let mut tip_at = conn.prepare(&format!(
            "SELECT block_height FROM {table} WHERE sortition_id = ?1 \
             ORDER BY block_height DESC LIMIT 1"
        ))?;
        let mut parent_of =
            conn.prepare("SELECT parent_sortition_id FROM snapshots WHERE sortition_id = ?1")?;
        let mut sortition_id = start.to_string();
        let mut steps = 0;
        while depth.is_none_or(|depth| steps < depth) {
            if let Some(stx) = tip_at
                .query_row([&sortition_id], |row| row.get(0))
                .optional()?
            {
                return Ok(Walk::Found(stx));
            }
            match parent_of
                .query_row([&sortition_id], |row| row.get::<_, String>(0))
                .optional()?
            {
                Some(parent) if parent != sortition_id => sortition_id = parent,
                _ => return Ok(Walk::Genesis),
            }
            steps += 1;
        }
        Ok(Walk::GaveUp)
    };
    let stx = match tip_at(
        "stacks_chain_tips_by_burn_view",
        &burn_tip,
        Some(TIP_SEARCH_DEPTH),
    )? {
        Walk::Found(stx) => Some(stx),
        Walk::Genesis => None,
        Walk::GaveUp => match tip_at("stacks_chain_tips", &burn_tip, None)? {
            Walk::Found(stx) => Some(stx),
            Walk::Genesis | Walk::GaveUp => None,
        },
    };
    Ok((btc, stx))
}

/// How a walk back through parent sortitions ended.
enum Walk {
    Found(u64),
    /// Ran out of parents.
    Genesis,
    /// Hit the depth bound first.
    GaveUp,
}

/// The node's canonical view, read from its on-disk sortition DB (read-only opens are safe while
/// the node runs). See [`canonical_tips`].
fn node_tip(deployment: &Deployment, data_dir: &Path) -> Tip {
    let mode = deployment.net.node.burnchain_mode.as_str();
    let node_dir = data_dir.join("chainstate/stacks-node").join(mode);
    let sort_db = node_dir.join("burnchain/sortition/marf.sqlite");
    let mut tip = Tip {
        service: "stacks-node",
        source: "node sortition db (on disk)".into(),
        stacks: None,
        bitcoin: None,
        note: None,
    };
    if !sort_db.exists() {
        tip.note = Some(format!(
            "no sortition db at {}, has the node run yet?",
            sort_db.display()
        ));
        return tip;
    }

    match rusqlite::Connection::open_with_flags(
        &sort_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .and_then(|conn| canonical_tips(&conn))
    {
        Ok((btc, stx)) => {
            tip.bitcoin = Some(btc);
            tip.stacks = stx;
            if stx.is_none() {
                tip.note = Some("no canonical stacks tip recorded yet".into());
            }
        }
        Err(e) => tip.note = Some(format!("could not read sortition db ({e})")),
    }
    tip
}

/// bitcoind's own height via bitcoin-cli inside the running container. Offline its state is
/// LevelDB, which we don't parse.
fn bitcoind_tip(deployment: &Deployment, data_dir: &Path, running: bool) -> Tip {
    let mut tip = Tip {
        service: "bitcoind",
        source: "bitcoin-cli (running container)".into(),
        stacks: None,
        bitcoin: None,
        note: None,
    };
    if !running {
        tip.note =
            Some("bitcoind is not running, height in LevelDB is not readable offline".into());
        return tip;
    }
    // bitcoin-cli inside the container authenticates via the datadir cookie file, no credentials
    // needed (and none appear in process args).
    let out = bitcoind_tip_command(deployment, data_dir).output();
    match out {
        Ok(o) if o.status.success() => {
            tip.bitcoin = String::from_utf8_lossy(&o.stdout).trim().parse().ok();
        }
        Ok(o) => {
            tip.note = Some(format!(
                "bitcoin-cli failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        }
        Err(e) => tip.note = Some(format!("could not run bitcoin-cli: {e}")),
    }
    tip
}

fn bitcoind_tip_command(deployment: &Deployment, data_dir: &Path) -> Command {
    let chain = format!("-chain={}", deployment.net.bitcoind.chain.as_str());
    crate::utils::docker::compose_exec(
        data_dir,
        "bitcoind",
        &["bitcoin-cli", &chain, "getblockcount"],
    )
}

/// The API's indexed tip from its Postgres chain_tip table (single-row table with block_height and
/// burn_block_height). Needs the postgres server up.
fn api_tip(deployment: &Deployment, data_dir: &Path, postgres_running: bool) -> Tip {
    let mut tip = Tip {
        service: "stacks-api",
        source: "postgres chain_tip table".into(),
        stacks: None,
        bitcoin: None,
        note: None,
    };
    if deployment.postgres.mode != ServiceMode::Enabled {
        tip.note = Some("API uses an external/disabled postgres, not checked by this tool".into());
        return tip;
    }
    if !postgres_running {
        tip.note = Some("postgres is not running, `stacksup start` to check the API's tip".into());
        return tip;
    }
    let out = api_tip_command(deployment, data_dir).output();
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let mut parts = text.trim().split('|');
            tip.stacks = parts.next().and_then(|s| s.trim().parse().ok());
            tip.bitcoin = parts.next().and_then(|s| s.trim().parse().ok());
            if tip.stacks.is_none() {
                tip.note = Some("chain_tip is empty, the API hasn't indexed a block yet".into());
            }
        }
        Ok(o) => {
            tip.note = Some(format!(
                "psql failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        }
        Err(e) => tip.note = Some(format!("could not run psql: {e}")),
    }
    tip
}

fn api_tip_command(deployment: &Deployment, data_dir: &Path) -> Command {
    let user = deployment.postgres.user.as_deref().unwrap_or("postgres");
    crate::utils::docker::compose_exec(
        data_dir,
        "postgres",
        &[
            "psql",
            "-U",
            user,
            "-d",
            "stacks_blockchain_api",
            "-tAc",
            "SELECT block_height, burn_block_height FROM stacks_blockchain_api.chain_tip",
        ],
    )
}

/// Services that keep on-disk state under chainstate/, with the running services that would be
/// corrupted by wiping it out from under them (stacks-api writes into postgres's data).
const CHAINSTATE_SERVICES: &[(&str, &[&str])] = &[
    ("bitcoind", &["bitcoind"]),
    ("stacks-node", &["stacks-node"]),
    ("stacks-signer", &["stacks-signer"]),
    ("signer-sidekick", &["signer-sidekick"]),
    ("postgres", &["postgres", "stacks-api"]),
];

pub fn wipe(data_dir: &Path, service: Option<&str>, yes: bool) -> Result<()> {
    let affected: &[&str] = match service {
        Some(name) => match CHAINSTATE_SERVICES.iter().find(|(n, _)| *n == name) {
            Some((_, users)) => users,
            None => bail!(
                "`{name}` has no on-disk chainstate, services with state: {}",
                CHAINSTATE_SERVICES
                    .iter()
                    .map(|(n, _)| *n)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
        None => &[],
    };
    let dir = match service {
        Some(name) => data_dir.join("chainstate").join(name),
        None => data_dir.join("chainstate"),
    };
    if !dir.exists() {
        println!("Nothing to wipe: {} does not exist.", dir.display());
        return Ok(());
    }

    // Wiping state under running containers corrupts them; refuse first.
    if let Some(running) = crate::utils::docker::running_services(data_dir) {
        let blocking: Vec<&String> = running
            .iter()
            .filter(|r| service.is_none() || affected.contains(&r.as_str()))
            .collect();
        if !blocking.is_empty() {
            bail!(
                "still running ({}), stop them first with `stacksup stop [service]`",
                blocking
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    let contents: Vec<String> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();

    println!(
        "{}",
        format!("This will permanently delete {}", dir.display()).yellow()
    );
    if !contents.is_empty() {
        println!(
            "{}",
            format!("  contents: {}", contents.join(", ")).yellow()
        );
    }
    println!(
        "{}",
        "Synced chainstate can take days to rebuild. THIS CANNOT BE UNDONE."
            .red()
            .bold()
    );

    if !yes {
        print!("Type 'yes' to delete, anything else to abort: ");
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if input.trim() != "yes" {
            println!("Aborted, nothing was deleted.");
            return Ok(());
        }
    }

    std::fs::remove_dir_all(&dir).with_context(|| format!("failed to delete {}", dir.display()))?;
    println!("Deleted {}", dir.display());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment(toml_str: &str) -> Deployment {
        crate::config::test_deployment(toml_str)
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("stacksup-cs-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A sortition DB with the columns `canonical_tips` reads, keyed like stacks-core's.
    /// Snapshots are `(sortition_id, parent, burn height, pox_valid, epoch2 stacks tip)`;
    /// tips are `(sortition_id, stacks height)` rows of `stacks_chain_tips_by_burn_view`.
    fn write_sortition_db(
        data_dir: &std::path::Path,
        epoch_id: i64,
        snapshots: &[(&str, &str, u64, bool, u64)],
        tips: &[(&str, u64)],
    ) {
        let dir = data_dir.join("chainstate/stacks-node/krypton/burnchain/sortition");
        std::fs::create_dir_all(&dir).unwrap();
        let conn = rusqlite::Connection::open(dir.join("marf.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE snapshots(sortition_id TEXT PRIMARY KEY, parent_sortition_id TEXT, \
               block_height INTEGER, burn_header_hash TEXT, pox_valid INTEGER, \
               canonical_stacks_tip_height INTEGER);\n\
             CREATE TABLE epochs(start_block_height INTEGER, end_block_height INTEGER, \
               epoch_id INTEGER);\n\
             CREATE TABLE stacks_chain_tips_by_burn_view(sortition_id TEXT PRIMARY KEY, \
               block_height INTEGER);\n\
             CREATE TABLE stacks_chain_tips(sortition_id TEXT PRIMARY KEY, \
               block_height INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO epochs VALUES (0, 9223372036854775807, ?1)",
            [epoch_id],
        )
        .unwrap();
        for (id, parent, btc, valid, stx) in snapshots {
            conn.execute(
                "INSERT INTO snapshots VALUES (?1, ?2, ?3, ?1, ?4, ?5)",
                rusqlite::params![id, parent, btc, valid, stx],
            )
            .unwrap();
        }
        for (id, stx) in tips {
            conn.execute(
                "INSERT INTO stacks_chain_tips_by_burn_view VALUES (?1, ?2)",
                rusqlite::params![id, stx],
            )
            .unwrap();
        }
    }

    fn tip_for(name: &str, write: impl FnOnce(&std::path::Path)) -> Tip {
        let dir = temp_dir(name);
        write(&dir);
        let s = deployment("network = \"testnet\"\n[stacks-node]\nmode = \"enabled\"");
        let tip = node_tip(&s, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        tip
    }

    #[test]
    fn nakamoto_tip_comes_from_chain_tips_not_the_snapshot() {
        let tip = tip_for("naka", |dir| {
            write_sortition_db(
                dir,
                EPOCH_30,
                &[("a", "a", 3025, true, 0), ("b", "a", 3026, true, 0)],
                &[("a", 10590), ("b", 10602)],
            )
        });
        assert_eq!(tip.bitcoin, Some(3026));
        // the snapshot's canonical_stacks_tip_height (0) lags post-Nakamoto
        assert_eq!(tip.stacks, Some(10602));
    }

    #[test]
    fn nakamoto_tip_walks_back_to_the_last_recorded_sortition() {
        let tip = tip_for("walk", |dir| {
            write_sortition_db(
                dir,
                EPOCH_30,
                &[
                    ("a", "a", 3024, true, 0),
                    ("b", "a", 3025, true, 0),
                    ("c", "b", 3026, true, 0),
                ],
                &[("a", 10590)],
            )
        });
        assert_eq!(tip.bitcoin, Some(3026));
        assert_eq!(tip.stacks, Some(10590));
    }

    #[test]
    fn non_canonical_forks_are_ignored_whichever_way_heights_point() {
        // fork "x" has the higher burn height but fewer stacks blocks, fork "y" the lower burn
        // height but more: neither is pox-valid, so neither may win
        let tip = tip_for("fork", |dir| {
            write_sortition_db(
                dir,
                EPOCH_30,
                &[
                    ("a", "a", 3025, true, 0),
                    ("b", "a", 3026, true, 0),
                    ("x", "b", 3027, false, 0),
                    ("y", "a", 3026, false, 0),
                ],
                &[("b", 10602), ("x", 10599), ("y", 10650)],
            )
        });
        assert_eq!(tip.bitcoin, Some(3026));
        assert_eq!(tip.stacks, Some(10602));
    }

    /// A schema-11 migration leaves `stacks_chain_tips_by_burn_view` empty while the legacy
    /// table still holds the tip. The bounded walk must give up (the chain is longer than the
    /// bound) and the legacy table must be searched from the burn tip.
    #[test]
    fn nakamoto_tip_falls_back_to_legacy_chain_tips_after_migration() {
        let tip = tip_for("legacy", |dir| {
            write_sortition_db(dir, EPOCH_30, &[], &[]);
            let conn = rusqlite::Connection::open(
                dir.join("chainstate/stacks-node/krypton/burnchain/sortition/marf.sqlite"),
            )
            .unwrap();
            conn.execute_batch("BEGIN").unwrap();
            let len = TIP_SEARCH_DEPTH as u64 + 10;
            for i in 0..len {
                let parent = if i == 0 {
                    "genesis-parent".into()
                } else {
                    format!("s{}", i - 1)
                };
                conn.execute(
                    "INSERT INTO snapshots VALUES (?1, ?2, ?3, ?1, 1, 0)",
                    rusqlite::params![format!("s{i}"), parent, 1000 + i],
                )
                .unwrap();
            }
            // the legacy tip sits near genesis, beyond the bounded walk's reach
            conn.execute("INSERT INTO stacks_chain_tips VALUES ('s3', 10602)", [])
                .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        });
        assert_eq!(tip.bitcoin, Some(1000 + TIP_SEARCH_DEPTH as u64 + 9));
        assert_eq!(tip.stacks, Some(10602));
    }

    #[test]
    fn nakamoto_walk_stops_at_genesis_without_searching_legacy() {
        // short chain: the bounded walk reaches genesis, which ends the search as upstream does
        let tip = tip_for("genesis", |dir| {
            write_sortition_db(
                dir,
                EPOCH_30,
                &[("a", "none", 3025, true, 0), ("b", "a", 3026, true, 0)],
                &[],
            );
            let conn = rusqlite::Connection::open(
                dir.join("chainstate/stacks-node/krypton/burnchain/sortition/marf.sqlite"),
            )
            .unwrap();
            conn.execute("INSERT INTO stacks_chain_tips VALUES ('a', 10602)", [])
                .unwrap();
        });
        assert_eq!(tip.stacks, None);
    }

    #[test]
    fn epoch2_tip_comes_from_the_snapshot() {
        let tip = tip_for("epoch2", |dir| {
            write_sortition_db(dir, 0x02050, &[("a", "a", 900, true, 726)], &[])
        });
        assert_eq!(tip.bitcoin, Some(900));
        assert_eq!(tip.stacks, Some(726));
    }

    #[test]
    fn nakamoto_without_recorded_tip_reports_note() {
        let tip = tip_for("none", |dir| {
            write_sortition_db(dir, EPOCH_30, &[("a", "a", 3026, true, 0)], &[])
        });
        assert_eq!(tip.bitcoin, Some(3026));
        assert_eq!(tip.stacks, None);
        assert!(tip.note.unwrap().contains("no canonical stacks tip"));
    }

    #[test]
    fn node_tip_without_dbs_reports_note() {
        let dir = temp_dir("empty");
        let s = deployment("network = \"testnet\"\n[stacks-node]\nmode = \"enabled\"");
        let tip = node_tip(&s, &dir);
        assert_eq!(tip.stacks, None);
        assert!(tip.note.unwrap().contains("has the node run yet"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn tip_probes_exec_through_this_deployments_compose_project() {
        let s = deployment(
            "name = \"testnet-b\"\nnetwork = \"mainnet\"\n[bitcoind]\nmode = \"enabled\"\n[stacks-api]\nmode = \"enabled\"\n[postgres]\nmode = \"enabled\"",
        );
        let dir = Path::new("/dd");
        let compose_file = crate::config::render::compose_file(dir);
        let compose_file = compose_file.to_string_lossy();

        let api = args(&api_tip_command(&s, dir));
        assert_eq!(api[..3], ["compose", "-f", &compose_file]);
        let expected = [
            "exec",
            "-T",
            "postgres",
            "psql",
            "-U",
            "postgres",
            "-d",
            "stacks_blockchain_api",
            "-tAc",
            "SELECT block_height, burn_block_height FROM stacks_blockchain_api.chain_tip",
        ];
        assert_eq!(api[3..], expected);

        let btc = args(&bitcoind_tip_command(&s, dir));
        assert_eq!(btc[..3], ["compose", "-f", &compose_file]);
        let expected = [
            "exec",
            "-T",
            "bitcoind",
            "bitcoin-cli",
            "-chain=main",
            "getblockcount",
        ];
        assert_eq!(btc[3..], expected);

        let s = deployment(
            "network = \"testnet\"\n[stacks-api]\nmode = \"enabled\"\n[postgres]\nmode = \"enabled\"\nuser = \"stacks\"",
        );
        let api = args(&api_tip_command(&s, dir));
        assert_eq!(api[7..9], ["-U", "stacks"]);
    }

    #[test]
    fn tip_probes_use_rendered_service_names() {
        let dir = temp_dir("services");
        let mut s = deployment(
            "network = \"mainnet\"\n[bitcoind]\nmode = \"enabled\"\n[stacks-node]\nmode = \"enabled\"\n[stacks-api]\nmode = \"enabled\"\n[postgres]\nmode = \"enabled\"",
        );
        s.postgres.password = Some("test-pg-password".into());
        s.stacks_node.auth_token = Some("test-node-token".into());
        s.bitcoind.rpc_user = Some("stacksup".into());
        s.bitcoind.rpc_password = Some("test-btc-password".into());
        crate::config::render::render(&s, &dir).unwrap();

        let compose_file = crate::config::render::compose_file(&dir);
        let compose: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(compose_file).unwrap()).unwrap();
        let services = compose["services"].as_mapping().unwrap();
        for cmd in [api_tip_command(&s, &dir), bitcoind_tip_command(&s, &dir)] {
            let service = args(&cmd)[5].clone();
            assert!(
                services.contains_key(service.as_str()),
                "{service} is not rendered"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wipe_rejects_services_without_state() {
        let dir = temp_dir("wipe-unknown");
        let err = wipe(&dir, Some("stacks-api"), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no on-disk chainstate"));
        assert!(err.contains("postgres")); // the valid list names postgres instead
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wipe_single_service_leaves_the_rest() {
        let dir = temp_dir("wipe-single");
        std::fs::create_dir_all(dir.join("chainstate/postgres")).unwrap();
        std::fs::create_dir_all(dir.join("chainstate/bitcoind")).unwrap();
        wipe(&dir, Some("postgres"), true).unwrap();
        assert!(!dir.join("chainstate/postgres").exists());
        assert!(dir.join("chainstate/bitcoind").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wipe_missing_dir_is_a_noop() {
        let dir = temp_dir("wipe-noop");
        assert!(wipe(&dir, None, true).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
