//! Stop or clear the failed state of a unit whose fragment and boot link are pinned.

use std::time::Duration;

use serde::Deserialize;

use crate::{bounded, invalid, parse, strings, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    budget_ms: u64,
    guarded_stop: Guard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guard {
    fragment: PathRevision,
    boot_link: PathRevision,
    #[serde(default)]
    reset_failed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathRevision {
    path: String,
    revision: String,
}

pub(crate) fn apply(system: &impl System, value: &serde_json::Value) -> Result<u32, Failure> {
    let Input {
        unit,
        budget_ms,
        guarded_stop: guard,
    } = parse(value)?;
    let Guard {
        fragment,
        boot_link,
        reset_failed,
    } = guard;
    let was_present = !fragment.revision.is_empty();
    if !crate::unit_once::concrete_service(&unit)
        || !(1_000..=300_000).contains(&budget_ms)
        || ![&fragment.path, &boot_link.path]
            .iter()
            .all(|path| bounded(path) && path.rsplit('/').next() == Some(unit.as_str()))
        || fragment.path == boot_link.path
        || reset_failed && (was_present || !boot_link.revision.is_empty())
    {
        return Err(invalid("guarded_stop"));
    }

    let unit_failed = |detail| Failure::new("unit.stop_failed", detail);
    let systemctl = |args: &[&str]| {
        let argv = [
            strings(&["/usr/bin/systemctl"]),
            strings(args),
            strings(&["--", &unit]),
        ]
        .concat();
        let exit = system
            .unit_bus()
            .systemctl(&argv, Duration::from_millis(budget_ms))
            .map_err(unit_failed)?;
        match exit.code {
            Some(0) => String::from_utf8(exit.stdout)
                .map_err(|_| unit_failed("invalid systemd response".into())),
            Some(124) if args[0] == "stop" => Err(Failure::new(
                "unit.stop_unconfirmed",
                "the stop job did not answer",
            )),
            _ => Err(unit_failed(
                String::from_utf8_lossy(&exit.stderr).trim().to_owned(),
            )),
        }
    };
    let check_paths = || {
        crate::file_revision::check(system, &fragment.path, &fragment.revision)?;
        crate::file_revision::check(system, &boot_link.path, &boot_link.revision)
    };
    check_paths()?;
    // A previous attempt can have unlinked the fragment before reloading the manager. Reload elsewhere in the plan,
    // then verify it is absent. Never stop an effective unit from a different fragment.
    if !was_present && !reset_failed {
        return Ok(0);
    }
    let shown = systemctl(&["show", "--property=LoadState,ActiveState,FragmentPath"])?;
    let value = |key| {
        shown.lines().find_map(|line| {
            let (field, value) = line.split_once('=')?;
            (field == key).then_some(value)
        })
    };
    let load = value("LoadState");
    let active = value("ActiveState").ok_or_else(|| unit_failed("missing ActiveState".into()))?;
    let verb = if reset_failed && load == Some("not-found") {
        if active != "failed" {
            return Ok(0);
        }
        "reset-failed"
    } else if load == Some("loaded")
        && value("FragmentPath") == Some(fragment.path.as_str())
        && was_present
    {
        "stop"
    } else {
        return Err(Failure::new(
            "unit.identity_conflict",
            "the effective fragment differs",
        ));
    };
    check_paths()?;
    systemctl(&[verb])?;
    Ok(1)
}
