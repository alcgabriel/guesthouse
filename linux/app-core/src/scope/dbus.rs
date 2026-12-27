//! D-Bus client for the user session's `org.freedesktop.systemd1`.

use super::{AttachError, STOP_USEC, StartError, SystemdBackend, UnitState};
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::proxy::Builder as ProxyBuilder;
use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedObjectPath, Value};

const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
/// systemd 229 keeps a scope's `ControlGroup` here. Later systemd moved it to [`UNIT`].
const SCOPE: &str = "org.freedesktop.systemd1.Scope";
const NO_SUCH_UNIT: &str = "org.freedesktop.systemd1.NoSuchUnit";
const UNIT_EXISTS: &str = "org.freedesktop.systemd1.UnitExists";
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";

pub(super) struct SessionSystemd {
    bus: Connection,
}

impl SessionSystemd {
    /// Connects to the session bus and returns a handle only when `org.freedesktop.systemd1` is owned.
    pub(super) fn connect() -> Option<Self> {
        let bus = Connection::session().ok()?;
        let owned = {
            let dbus = DBusProxy::new(&bus).ok()?;
            let name = zbus::names::BusName::try_from(SYSTEMD).ok()?;
            dbus.name_has_owner(name).unwrap_or(false)
        };
        owned.then_some(Self { bus })
    }

    fn uncached_proxy<'p>(&self, path: &'p str, interface: &'p str) -> Result<Proxy<'p>, zbus::Error> {
        ProxyBuilder::<Proxy<'p>>::new(&self.bus)
            .destination(SYSTEMD)?
            .path(path)?
            .interface(interface)?
            .cache_properties(CacheProperties::No)
            .build()
    }

    fn manager(&self) -> Result<Proxy<'static>, String> {
        self.uncached_proxy(MANAGER_PATH, MANAGER).map_err(|error| error.to_string())
    }
}

fn is_unknown_method(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::MethodError(name, _, _) => name.as_str() == UNKNOWN_METHOD,
        zbus::Error::FDO(fdo) => matches!(**fdo, zbus::fdo::Error::UnknownMethod(_)),
        _ => false,
    }
}

fn is_missing_unit(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::MethodError(name, _, _) => matches!(name.as_str(), NO_SUCH_UNIT | UNKNOWN_OBJECT),
        zbus::Error::FDO(fdo) => matches!(**fdo, zbus::fdo::Error::UnknownObject(_)),
        _ => false,
    }
}

fn is_unit_exists(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == UNIT_EXISTS)
}

pub(super) fn transient_scope_properties(
    pid: u32,
    before: Option<&str>,
) -> Vec<(&'static str, Value<'static>)> {
    // Leave `Slice` unset so systemd uses the user manager's default slice (app.slice on current
    // systemd, -.slice on older versions) instead of creating a nested user.slice. `Delegate=true`
    // is required by systemd for `AttachProcessesToUnit` to move later tasks into the scope.
    let mut properties = vec![
        ("PIDs", Value::from(vec![pid])),
        ("Delegate", Value::from(true)),
        ("TimeoutStopUSec", Value::from(STOP_USEC)),
    ];
    // Units stop in the reverse of the order they start in, so the starter's `ExecStop=` is done
    // before systemd ends the VM.
    properties.extend(before.map(|unit| ("Before", Value::from(vec![unit.to_owned()]))));
    properties
}

impl SystemdBackend for SessionSystemd {
    fn unit_state(&self, unit: &str) -> Result<UnitState, String> {
        let path = match self.manager()?.call::<_, _, OwnedObjectPath>("GetUnit", &(unit,)) {
            Ok(path) => path.as_str().to_owned(),
            Err(error) if is_missing_unit(&error) => return Ok(UnitState::Missing),
            Err(error) => return Err(error.to_string()),
        };
        let active_state = {
            let proxy = self.uncached_proxy(&path, UNIT).map_err(|error| error.to_string())?;
            match proxy.get_property::<String>("ActiveState") {
                Ok(active_state) => active_state,
                Err(error) if is_missing_unit(&error) => return Ok(UnitState::Missing),
                Err(error) => return Err(error.to_string()),
            }
        };
        Ok(UnitState::Present { path, active_state })
    }

    fn start_transient_scope(&self, unit: &str, pid: u32, before: Option<&str>) -> Result<(), StartError> {
        let properties = transient_scope_properties(pid, before);
        let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
        let manager = self.manager().map_err(StartError::Other)?;
        match manager.call_method("StartTransientUnit", &(unit, "fail", properties, aux)) {
            Ok(_) => Ok(()),
            Err(error) if is_unit_exists(&error) => Err(StartError::UnitExists),
            Err(error) => Err(StartError::Other(error.to_string())),
        }
    }

    fn attach_process(&self, unit: &str, pid: u32) -> Result<(), AttachError> {
        let manager = self.manager().map_err(AttachError::Other)?;
        match manager.call_method("AttachProcessesToUnit", &(unit, "", vec![pid])) {
            Ok(_) => Ok(()),
            Err(error) if is_unknown_method(&error) => Err(AttachError::Unsupported),
            Err(error) if is_missing_unit(&error) => Err(AttachError::NoSuchUnit),
            Err(error) => Err(AttachError::Other(error.to_string())),
        }
    }

    fn control_group(&self, unit_path: &str) -> Result<String, String> {
        let mut last = String::from("ControlGroup is not on this unit");
        for interface in [SCOPE, UNIT] {
            match self
                .uncached_proxy(unit_path, interface)
                .and_then(|proxy| proxy.get_property::<String>("ControlGroup"))
            {
                Ok(group) if !group.is_empty() => return Ok(group),
                Ok(_) => last = format!("{interface} has an empty ControlGroup"),
                Err(error) => last = error.to_string(),
            }
        }
        Err(last)
    }

    fn reset_failed(&self, unit: &str) {
        if let Ok(manager) = self.manager() {
            let _ = manager.call_method("ResetFailedUnit", &(unit,));
        }
    }
}
