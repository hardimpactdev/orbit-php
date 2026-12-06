//! Saved state from the Python power engine. Only the matching live guest can use it.
use sha2::{Digest, Sha256};
use serde::Deserialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

use crate::incus::Instance;
use crate::plan::{self, Plan, Process, Range, MAX_METADATA};
use crate::{invalid, load, remove, valid_id, Identity};

#[derive(Deserialize)]
struct Target {
    schema_version: u32,
    instance_id: u64,
    incus_project: String,
    incus_name: String,
    incarnation: String,
}

#[derive(Deserialize)]
struct Limits {
    host_boot_id: String,
    cgroup_inode: u64,
    opened: Vec<Limit>,
}

#[derive(Deserialize)]
struct Limit {
    relative_cgroup_path: PathBuf,
    previous_value: String,
}

#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    generation: String,
    instance_id: u64,
    sleep_operation_id: u64,
    incus_project: String,
    incus_name: String,
    incarnation: String,
    host_boot_id: String,
    cgroup_relative_path: String,
    cgroup_device: u64,
    cgroup_inode: u64,
    init_host_pid: u32,
    init_start_ticks: u64,
    page_size: u64,
    processes: Vec<ManifestProcess>,
    range_count: usize,
    resident_mapping_bytes: u64,
    ranges_file_bytes: usize,
    ranges_sha256: String,
}

#[derive(Deserialize)]
struct ManifestProcess {
    host_pid: u32,
    start_ticks: u64,
    first_range: usize,
    range_count: usize,
    resident_pages: u64,
}

pub(crate) struct Saved {
    base: PathBuf,
    limits: Limits,
}

impl Saved {
    pub(crate) fn for_guest(
        state: &Path,
        id: &str,
        instance: &Instance,
        identity: &Identity,
    ) -> Option<Self> {
        let base = state.join("instances").join(id);
        let target = load::<Target>(&base.join("target.json")).ok()?;
        let limits = load::<Limits>(&base.join("limits.json")).ok()?;
        let root = Path::new(&identity.cgroup);
        if target.schema_version != 1
            || target.instance_id.to_string() != id
            || target.incus_project != instance.project
            || target.incus_name != instance.name
            || target.incarnation != instance.incarnation
            || limits.host_boot_id != identity.boot
            || limits.cgroup_inode != identity.inode
            || limits.opened.iter().any(|entry| {
                entry.previous_value != "0"
                    || !entry.relative_cgroup_path.starts_with(root)
                    || entry.relative_cgroup_path.components().any(|part| !matches!(part, Component::Normal(_)))
            })
        {
            return None;
        }
        Some(Self { base, limits })
    }

    pub(crate) fn close(&self, cgroups: &Path) -> io::Result<()> {
        for entry in &self.limits.opened {
            let path = cgroups.join(&entry.relative_cgroup_path).join("memory.swap.max");
            match fs::write(path, &entry.previous_value) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        remove_dir(&self.base.join("plan"))?;
        remove(&self.base.join("sleep.json"))?;
        remove(&self.base.join("limits.json"))
    }

    pub(crate) fn plan(
        &self,
        id: &str,
        instance: &Instance,
        identity: &Identity,
        init_ticks: u64,
    ) -> Result<Plan, &'static str> {
        let folder = self.base.join("plan");
        if !folder.exists() {
            return Err("no_plan");
        }
        read_plan(&folder, &self.base, id, instance, identity, init_ticks)
    }
}

fn read_plan(
    folder: &Path,
    base: &Path,
    id: &str,
    instance: &Instance,
    identity: &Identity,
    init_ticks: u64,
) -> Result<Plan, &'static str> {
    let bad = "plan_invalid";
    let manifest = load::<Manifest>(&folder.join("manifest.json")).map_err(|_| bad)?;
    let sleep = load::<serde_json::Value>(&base.join("sleep.json")).map_err(|_| bad)?;
    if manifest.schema_version != 1
        || manifest.instance_id.to_string() != id
        || manifest.sleep_operation_id == 0
        || sleep["sleep_operation_id"] != manifest.sleep_operation_id
        || sleep["prepared_restore"]["generation"] != manifest.generation
        || manifest.incus_project != instance.project
        || manifest.incus_name != instance.name
        || manifest.incarnation != instance.incarnation
        || manifest.host_boot_id != identity.boot
        || manifest.cgroup_relative_path != identity.cgroup
        || manifest.cgroup_device != identity.device
        || manifest.cgroup_inode != identity.inode
        || manifest.init_host_pid != instance.pid
        || manifest.init_start_ticks != init_ticks
    {
        return Err("plan_stale");
    }
    const HEADER: usize = 32;
    const RECORD: usize = 24;
    let size = manifest.range_count.checked_mul(RECORD).and_then(|n| n.checked_add(HEADER)).ok_or(bad)?;
    if size != manifest.ranges_file_bytes || size > MAX_METADATA || manifest.page_size == 0 {
        return Err(bad);
    }
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW)
        .open(folder.join("ranges.bin")).map_err(|_| bad)?;
    let mut bytes = Vec::new();
    file.take((size + 1) as u64).read_to_end(&mut bytes).map_err(|_| bad)?;
    if bytes.len() != size
        || format!("{:x}", Sha256::digest(&bytes)) != manifest.ranges_sha256
        || &bytes[..8] != b"ORBRNG1\0"
        || word(&bytes[8..12]) != Some(1)
        || word(&bytes[12..16]) != Some(RECORD as u32)
        || double(&bytes[16..24]) != Some(manifest.range_count as u64)
        || word(&bytes[24..28]).map(u64::from) != Some(manifest.page_size)
        || word(&bytes[28..32]) != Some(0)
    {
        return Err(bad);
    }
    let mut next = 0;
    let mut total = 0_u64;
    let mut processes = Vec::new();
    for (index, process) in manifest.processes.into_iter().enumerate() {
        let end = next.checked_add(process.range_count).ok_or(bad)?;
        if process.host_pid == 0 || process.start_ticks == 0
            || process.first_range != next || end > manifest.range_count {
            return Err(bad);
        }
        let mut ranges = Vec::new();
        let mut previous_end = 0;
        let mut size = 0_u64;
        for data in bytes[HEADER + RECORD * next..HEADER + RECORD * end].chunks_exact(RECORD) {
            let start = double(&data[8..16]).ok_or(bad)?;
            let length = double(&data[16..24]).ok_or(bad)?;
            if word(&data[..4]).map(|value| value as usize) != Some(index)
                || word(&data[4..8]) != Some(0)
                || start == 0 || start < previous_end
            {
                return Err(bad);
            }
            previous_end = start.checked_add(length).ok_or(bad)?;
            size = size.checked_add(length).ok_or(bad)?;
            ranges.push(Range { start, length });
        }
        if process.resident_pages.checked_mul(manifest.page_size) != Some(size) {
            return Err(bad);
        }
        next = end;
        total = total.checked_add(size).ok_or(bad)?;
        processes.push(Process { pid: process.host_pid, start_ticks: process.start_ticks, ranges });
    }
    let plan = Plan {
        version: 1, operation: manifest.sleep_operation_id.to_string(), identity: identity.clone(),
        init_pid: instance.pid, init_start_ticks: init_ticks, page_size: manifest.page_size, processes,
    };
    if next != manifest.range_count || total != manifest.resident_mapping_bytes || !plan::valid(&plan) {
        return Err(bad);
    }
    Ok(plan)
}

fn word(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn double(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn discard(state: &Path, requests: &Path, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Err(invalid(crate::DISCARD_FAILED));
    }
    let instances = state.join("instances");
    remove_dir(&instances.join(id))?;
    sync_directory(&instances)?;
    let prefix = format!("app-instance-{id}-op-");
    for folder in [&state.join("outcomes"), requests] {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_str().and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.split_once('.')).is_some_and(|(op, extension)| {
                    valid_id(op) && !extension.is_empty()
                        && extension.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                }) {
                remove(&entry.path())?;
            }
        }
        sync_directory(folder)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    match File::open(path) {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
