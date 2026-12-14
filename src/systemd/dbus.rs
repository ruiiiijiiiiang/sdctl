use std::{
    collections::HashMap,
    io::{Error, Result},
    path::Path,
    sync::{Mutex, MutexGuard, OnceLock},
};

use futures::{StreamExt, stream};
use serde::Deserialize;
use zbus::{
    Connection, Result as ZbusResult,
    proxy::CacheProperties,
    zvariant::{Type, Value},
    {proxy, zvariant::OwnedObjectPath},
};

use crate::models::{
    AttemptResult, UnitAction, UnitActiveState, UnitEnablementState, UnitInfo, UnitLoadState,
    UnitScope,
};

#[derive(Debug, Deserialize, Type)]
pub struct UnitRow {
    pub name: String,
    pub description: String,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
    pub _following: String,
    pub path: OwnedObjectPath,
    pub _job_id: u32,
    pub _job_type: String,
    pub _job_path: OwnedObjectPath,
}

#[derive(Clone, Debug)]
struct EnablementInfo {
    pub path: String,
    pub state: String,
}

type UnitFileState = (String, String);
type UnitFileChange = (String, String, String);
type UnitFileChanges = Vec<UnitFileChange>;
#[derive(Default)]
struct UnitMetadataCache {
    generation: u64,
    enablement: HashMap<(UnitScope, String), EnablementInfo>,
    can_reload: HashMap<(UnitScope, OwnedObjectPath), bool>,
}

static UNIT_METADATA_CACHE: OnceLock<Mutex<UnitMetadataCache>> = OnceLock::new();

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    fn list_units(&self) -> ZbusResult<Vec<UnitRow>>;
    fn list_unit_files(&self) -> ZbusResult<Vec<(String, String)>>;
    fn load_unit(&self, name: &str) -> ZbusResult<OwnedObjectPath>;
    fn get_unit_file_state(&self, name: &str) -> ZbusResult<String>;

    #[zbus(allow_interactive_auth)]
    fn start_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;
    #[zbus(allow_interactive_auth)]
    fn stop_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;
    #[zbus(allow_interactive_auth)]
    fn restart_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;
    #[zbus(allow_interactive_auth)]
    fn reload_unit(&self, name: &str, mode: &str) -> ZbusResult<OwnedObjectPath>;
    #[zbus(name = "ResetFailedUnit", allow_interactive_auth)]
    fn reset_failed(&self, name: &str) -> ZbusResult<()>;
    #[zbus(allow_interactive_auth)]
    fn enable_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> ZbusResult<(bool, UnitFileChanges)>;
    #[zbus(allow_interactive_auth)]
    fn disable_unit_files(&self, files: Vec<String>, runtime: bool) -> ZbusResult<UnitFileChanges>;
    #[zbus(allow_interactive_auth)]
    fn mask_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> ZbusResult<UnitFileChanges>;
    #[zbus(allow_interactive_auth)]
    fn unmask_unit_files(&self, files: Vec<String>, runtime: bool) -> ZbusResult<UnitFileChanges>;

    #[zbus(allow_interactive_auth)]
    fn start_transient_unit(
        &self,
        name: &str,
        mode: &str,
        properties: Vec<(&str, Value<'_>)>,
        aux: Vec<(&str, Vec<(&str, Value<'_>)>)>,
    ) -> ZbusResult<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait SystemdUnit {
    #[zbus(property)]
    fn id(&self) -> ZbusResult<String>;
    #[zbus(property)]
    fn description(&self) -> ZbusResult<String>;
    #[zbus(property)]
    fn load_state(&self) -> ZbusResult<String>;
    #[zbus(property)]
    fn active_state(&self) -> ZbusResult<String>;
    #[zbus(property)]
    fn sub_state(&self) -> ZbusResult<String>;
    #[zbus(property)]
    fn can_reload(&self) -> ZbusResult<bool>;
    #[zbus(property)]
    fn fragment_path(&self) -> ZbusResult<String>;
}

pub async fn get_unit_fragment_path(unit_path: &OwnedObjectPath, scope: &str) -> Result<String> {
    let connection = if scope == "session" {
        Connection::session().await
    } else {
        Connection::system().await
    }
    .map_err(|e| Error::other(format!("D-Bus connect failed: {e}")))?;

    let unit = SystemdUnitProxy::builder(&connection)
        .path(unit_path.clone())
        .map_err(|e| Error::other(format!("Proxy builder failed: {e}")))?
        .build()
        .await
        .map_err(|e| Error::other(format!("Proxy build failed: {e}")))?;

    unit.fragment_path()
        .await
        .map_err(|e| Error::other(format!("Failed to get FragmentPath: {e}")))
}

pub async fn fetch_units_from_scope<F: Future<Output = bool> + Send>(
    scope: UnitScope,
    publish: impl Fn(Vec<UnitInfo>, bool) -> F,
) -> Result<()> {
    let generation = unit_metadata_cache().generation;
    let connection = match scope {
        UnitScope::Session => Connection::session().await,
        UnitScope::Global => Connection::system().await,
    }
    .map_err(|e| Error::other(format!("D-Bus connect failed: {e}")))?;

    let manager = SystemdManagerProxy::new(&connection)
        .await
        .map_err(|e| Error::other(format!("Proxy create failed: {e}")))?;

    let mut units: Vec<_> = manager
        .list_units()
        .await
        .map_err(|e| Error::other(format!("list_units failed: {e}")))?
        .into_iter()
        .map(|unit| {
            let active_state = unit
                .active_state
                .parse()
                .unwrap_or(UnitActiveState::Unknown);
            let can_reload = active_state == UnitActiveState::Active
                && cached_reloadability(scope, &unit.path).unwrap_or(false);
            UnitInfo {
                name: unit.name,
                description: unit.description,
                scope,
                load_state: unit
                    .load_state
                    .parse::<UnitLoadState>()
                    .unwrap_or(UnitLoadState::Unknown),
                active_state,
                enablement_state: UnitEnablementState::Unknown,
                can_reload,
                sub_state: unit.sub_state,
                path: unit.path,
                fragment_path: String::new(),
            }
        })
        .collect();

    if !publish(units.clone(), false).await || units.is_empty() {
        return Ok(());
    }

    let unit_file_states = manager
        .list_unit_files()
        .await
        .map(build_unit_file_state_map);
    if let Ok(unit_file_states) = unit_file_states {
        units = stream::iter(units.into_iter().map(|mut unit| {
            let manager = &manager;
            let unit_file_states = &unit_file_states;
            async move {
                let info = resolve_enablement_state(
                    manager,
                    scope,
                    &unit.name,
                    unit_file_states,
                    generation,
                )
                .await;
                unit.enablement_state = info.state.parse().unwrap_or(UnitEnablementState::Unknown);
                unit.fragment_path = info.path;
                unit
            }
        }))
        .buffered(10)
        .collect()
        .await;

        if !publish(units.clone(), true).await {
            return Ok(());
        }
    }

    let units: Vec<_> = stream::iter(units.into_iter().map(|mut unit| {
        let connection = &connection;
        async move {
            let previous = unit.can_reload;
            if unit.active_state == UnitActiveState::Active {
                unit.can_reload =
                    resolve_can_reload(scope, connection, &unit.path, generation).await;
            }
            let changed = unit.can_reload != previous;
            (unit, changed)
        }
    }))
    .buffered(10)
    .collect()
    .await;

    if units.iter().any(|(_, changed)| *changed) {
        publish(units.into_iter().map(|(unit, _)| unit).collect(), false).await;
    }

    Ok(())
}

async fn unit_can_reload(connection: &Connection, unit_path: &OwnedObjectPath) -> ZbusResult<bool> {
    SystemdUnitProxy::builder(connection)
        .path(unit_path.clone())?
        .cache_properties(CacheProperties::No)
        .build()
        .await?
        .can_reload()
        .await
}

async fn resolve_can_reload(
    scope: UnitScope,
    connection: &Connection,
    unit_path: &OwnedObjectPath,
    generation: u64,
) -> bool {
    if let Some(can_reload) = cached_reloadability(scope, unit_path) {
        return can_reload;
    }

    let Ok(can_reload) = unit_can_reload(connection, unit_path).await else {
        return false;
    };
    let mut cache = unit_metadata_cache();
    if cache.generation == generation {
        cache
            .can_reload
            .insert((scope, unit_path.clone()), can_reload);
    }
    can_reload
}

fn cached_reloadability(scope: UnitScope, unit_path: &OwnedObjectPath) -> Option<bool> {
    unit_metadata_cache()
        .can_reload
        .get(&(scope, unit_path.clone()))
        .copied()
}

pub async fn perform_unit_action(
    name: &str,
    scope: UnitScope,
    action: UnitAction,
) -> AttemptResult {
    match run_dbus_unit_action(name, scope, action).await {
        Ok(res) => res,
        Err(e) => AttemptResult {
            success: false,
            error: Some(e.to_string()),
        },
    }
}

async fn run_dbus_unit_action(
    name: &str,
    scope: UnitScope,
    action: UnitAction,
) -> ZbusResult<AttemptResult> {
    let connection = match scope {
        UnitScope::Session => Connection::session().await?,
        UnitScope::Global => Connection::system().await?,
    };
    let manager = SystemdManagerProxy::new(&connection).await?;

    let mut invalidate_enablement_cache = false;

    match action {
        UnitAction::Start => {
            manager.start_unit(name, "replace").await?;
        }
        UnitAction::Stop => {
            manager.stop_unit(name, "replace").await?;
        }
        UnitAction::Restart => {
            manager.restart_unit(name, "replace").await?;
        }
        UnitAction::Reload => {
            manager.reload_unit(name, "replace").await?;
        }
        UnitAction::ResetFailed => {
            manager.reset_failed(name).await?;
        }
        UnitAction::Enable => {
            manager
                .enable_unit_files(vec![name.to_string()], false, true)
                .await?;
            invalidate_enablement_cache = true;
        }
        UnitAction::Disable => {
            manager
                .disable_unit_files(vec![name.to_string()], false)
                .await?;
            invalidate_enablement_cache = true;
        }
        UnitAction::Mask => {
            manager
                .mask_unit_files(vec![name.to_string()], false, true)
                .await?;
            invalidate_enablement_cache = true;
        }
        UnitAction::Unmask => {
            manager
                .unmask_unit_files(vec![name.to_string()], false)
                .await?;
            invalidate_enablement_cache = true;
        }
    }

    if invalidate_enablement_cache {
        clear_unit_metadata_cache();
    }

    Ok(AttemptResult {
        success: true,
        error: None,
    })
}

fn build_unit_file_state_map(unit_files: Vec<UnitFileState>) -> HashMap<String, EnablementInfo> {
    unit_files
        .into_iter()
        .filter_map(|(path, state)| {
            let name = Path::new(&path).file_name()?.to_str()?.to_string();
            Some((name, EnablementInfo { path, state }))
        })
        .collect()
}

fn unit_has_file(unit_name: &str) -> bool {
    unit_name.ends_with(".service")
        || unit_name.ends_with(".socket")
        || unit_name.ends_with(".timer")
        || unit_name.ends_with(".mount")
        || unit_name.ends_with(".automount")
        || unit_name.ends_with(".path")
        || unit_name.ends_with(".swap")
        || unit_name.ends_with(".target")
        || unit_name.ends_with(".slice")
}

fn template_unit_name(unit_name: &str) -> Option<String> {
    let (stem, suffix) = unit_name.rsplit_once('.')?;
    let (template, _) = stem.split_once('@')?;
    Some(format!("{template}@.{suffix}"))
}

async fn resolve_enablement_state(
    manager: &SystemdManagerProxy<'_>,
    scope: UnitScope,
    unit_name: &str,
    unit_file_states: &HashMap<String, EnablementInfo>,
    generation: u64,
) -> EnablementInfo {
    if let Some(res) = resolve_cached_enablement_state(scope, unit_name, unit_file_states) {
        return res;
    }

    let state = manager
        .get_unit_file_state(unit_name)
        .await
        .unwrap_or_else(|_| "transient".to_string());

    let res = EnablementInfo {
        state,
        path: String::new(),
    };
    let mut cache = unit_metadata_cache();
    if cache.generation == generation {
        cache
            .enablement
            .insert((scope, unit_name.to_string()), res.clone());
    }
    res
}

fn resolve_cached_enablement_state(
    scope: UnitScope,
    unit_name: &str,
    unit_file_states: &HashMap<String, EnablementInfo>,
) -> Option<EnablementInfo> {
    if let Some(info) = unit_file_states.get(unit_name).cloned().or_else(|| {
        template_unit_name(unit_name)
            .and_then(|template_name| unit_file_states.get(&template_name).cloned())
    }) {
        return Some(info);
    }

    if !unit_has_file(unit_name) {
        return Some(EnablementInfo {
            state: "static".to_string(),
            path: String::new(),
        });
    }

    unit_metadata_cache()
        .enablement
        .get(&(scope, unit_name.to_string()))
        .cloned()
}

fn unit_metadata_cache() -> MutexGuard<'static, UnitMetadataCache> {
    UNIT_METADATA_CACHE
        .get_or_init(|| Mutex::new(UnitMetadataCache::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn clear_unit_metadata_cache() {
    let mut cache = unit_metadata_cache();
    cache.generation += 1;
    cache.enablement.clear();
    cache.can_reload.clear();
}

#[cfg(test)]
mod tests {
    use super::{build_unit_file_state_map, template_unit_name, unit_has_file};

    #[test]
    fn build_unit_file_state_map_keeps_basename_keys() {
        let map = build_unit_file_state_map(vec![
            (
                "/usr/lib/systemd/system/ssh.service".to_string(),
                "enabled".to_string(),
            ),
            (
                "/etc/systemd/system/custom.socket".to_string(),
                "masked".to_string(),
            ),
        ]);

        assert_eq!(map.len(), 2);
        assert!(map.contains_key("ssh.service"));
        assert!(map.contains_key("custom.socket"));
        assert_eq!(map["ssh.service"].state, "enabled");
    }

    #[test]
    fn template_unit_name_handles_instance_units() {
        assert_eq!(
            template_unit_name("getty@tty1.service"),
            Some("getty@.service".to_string())
        );
        assert_eq!(template_unit_name("ssh.service"), None);
    }

    #[test]
    fn unit_has_file_recognizes_regular_unit_suffixes() {
        assert!(unit_has_file("ssh.service"));
        assert!(unit_has_file("ssh.socket"));
        assert!(unit_has_file("foo.target"));
        assert!(!unit_has_file("dbus"));
    }
}
