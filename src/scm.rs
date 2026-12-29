//! The commands, as calls to the service control manager.

use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, FILETIME, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, RegQueryInfoKeyW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE};
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::account::{self, Credentials};
use crate::config::Config;
use crate::util::{code, wide, Error, Result};
use crate::wlog;

/// A handle to the service control manager or to a service.
pub struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Handle> {
    let handle = unsafe { OpenSCManagerW(null(), null(), access) };
    if handle.is_null() {
        return Err(Error::last("Failed to open the service control manager."));
    }
    Ok(Handle(handle))
}

/// Fails with exit code 1060 when the service is not installed.
fn open(scm: &Handle, id: &str, access: u32) -> Result<Handle> {
    let handle = unsafe { OpenServiceW(scm.0, wide(id).as_ptr(), access) };
    if handle.is_null() {
        return Err(Error::last(&format!("Failed to open the service '{id}'.")));
    }
    Ok(Handle(handle))
}

fn query(service: &Handle) -> Result<SERVICE_STATUS> {
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { QueryServiceStatus(service.0, &mut status) } == 0 {
        return Err(Error::last("Failed to query the service status."));
    }
    Ok(status)
}

/// `status`: prints the state, returns the exit code (0 stopped, 1 active, 1060 not installed).
pub fn status(config: &Config) -> Result<i32> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let service = match open(&scm, &config.id, SERVICE_QUERY_STATUS) {
        Ok(service) => service,
        Err(e) if e.code == code::SERVICE_DOES_NOT_EXIST as i32 => {
            crate::util::out("NonExistent");
            return Ok(e.code);
        }
        Err(e) => return Err(e),
    };
    let state = query(&service)?.dwCurrentState;
    crate::util::out(match state {
        SERVICE_START_PENDING => "Active (starting)",
        SERVICE_STOP_PENDING => "Active (stopping)",
        SERVICE_RUNNING => "Active (running)",
        SERVICE_CONTINUE_PENDING => "Active (continuing)",
        SERVICE_PAUSE_PENDING => "Active (pausing)",
        SERVICE_PAUSED => "Active (paused)",
        _ => "Inactive (stopped)",
    });
    Ok(if state == SERVICE_STOPPED { 0 } else { 1 })
}

/// A list of names as one string: each ends with NUL, the list ends with another one.
fn multi_string(items: &[String]) -> Vec<u16> {
    let mut list: Vec<u16> = Vec::new();
    for item in items {
        list.extend(item.encode_utf16());
        list.push(0);
    }
    list.push(0);
    list
}

pub fn install(config: &Config, config_path: Option<&Path>, credentials: &Credentials) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    wlog::info(&format!("Installing service '{}'...", config.label()));

    // no name means LocalSystem
    let user = credentials.username.as_deref().and_then(account::canonical);
    let user = user.as_deref();
    if let Some(user) = user {
        // built-in and virtual accounts have the right by nature; <allowservicelogon>false</allowservicelogon> opts out
        let wanted = config.account.as_ref().map_or(true, |account| account.allow_service_logon);
        if wanted && !account::is_built_in(user) && !account::is_virtual(user) {
            account::grant_service_logon(user)?;
        }
    }

    // the service runs this executable; it finds the configuration by its own name unless a path was given
    let exe = std::env::current_exe().map_err(|e| Error::config(format!("Cannot locate the executable: {e}")))?;
    let mut command = format!("\"{}\"", exe.display());
    if let Some(path) = config_path {
        let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        command.push_str(&format!(" \"{}\"", full.display()));
    }

    let mut service_type = SERVICE_WIN32_OWN_PROCESS;
    if config.interactive && user.is_none() {
        service_type |= SERVICE_INTERACTIVE_PROCESS;
    }
    let dependencies = multi_string(&config.depend);
    let user_wide = user.map(wide);
    let password_wide = user.and(credentials.password.as_deref()).map(wide);

    let handle = unsafe {
        CreateServiceW(
            scm.0,
            wide(&config.id).as_ptr(),
            wide(&config.name).as_ptr(),
            SERVICE_ALL_ACCESS,
            service_type,
            config.start_mode,
            SERVICE_ERROR_NORMAL,
            wide(&command).as_ptr(),
            null(),
            null_mut(),
            if config.depend.is_empty() { null() } else { dependencies.as_ptr() },
            user_wide.as_ref().map_or(null(), |w| w.as_ptr()),
            password_wide.as_ref().map_or(null(), |w| w.as_ptr()),
        )
    };
    if handle.is_null() {
        return Err(Error::last("Failed to install the service."));
    }
    let service = Handle(handle);

    if let Err(e) = apply_settings(&service, config, false) {
        // a half configured service is not left behind
        unsafe { DeleteService(service.0) };
        return Err(e);
    }
    wlog::info(&format!("Service '{}' was installed successfully.", config.label()));
    Ok(())
}

/// The settings that are not arguments of CreateService or ChangeServiceConfig.
fn apply_settings(service: &Handle, config: &Config, refresh: bool) -> Result<()> {
    let change = |level: u32, info: *const core::ffi::c_void, what: &str| -> Result<()> {
        if unsafe { ChangeServiceConfig2W(service.0, level, info) } == 0 {
            return Err(Error::last(&format!("Failed to configure {what}.")));
        }
        Ok(())
    };

    if refresh || !config.description.is_empty() {
        let mut text = wide(&config.description);
        let info = SERVICE_DESCRIPTIONW { lpDescription: text.as_mut_ptr() };
        change(SERVICE_CONFIG_DESCRIPTION, &info as *const _ as _, "the description")?;
    }

    // on a refresh, actions removed from the file are removed from the service: no action with a list given clears them
    if refresh || !config.failure_actions.is_empty() {
        if config.failure_actions.iter().any(|action| action.kind == SC_ACTION_REBOOT) {
            enable_shutdown_privilege();
        }
        let mut actions: Vec<SC_ACTION> =
            config.failure_actions.iter().map(|action| SC_ACTION { Type: action.kind, Delay: action.delay_ms }).collect();
        let info = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: if actions.is_empty() { 0 } else { config.reset_failure_secs },
            lpRebootMsg: null_mut(),
            lpCommand: null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        change(SERVICE_CONFIG_FAILURE_ACTIONS, &info as *const _ as _, "the failure actions")?;
    }

    let delayed = config.start_mode == SERVICE_AUTO_START && config.delayed_auto_start;
    if delayed || (refresh && config.start_mode == SERVICE_AUTO_START) {
        let info = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: delayed as i32 };
        change(SERVICE_CONFIG_DELAYED_AUTO_START_INFO, &info as *const _ as _, "the delayed automatic start")?;
    }

    // 3 minutes is what Windows gives a service that never set it
    if let Some(timeout) = config.preshutdown_timeout_ms.or(refresh.then_some(180_000)) {
        let info = SERVICE_PRESHUTDOWN_INFO { dwPreshutdownTimeout: timeout };
        change(SERVICE_CONFIG_PRESHUTDOWN_INFO, &info as *const _ as _, "the preshutdown timeout")?;
    }

    if let Some(sddl) = &config.security_descriptor {
        let mut descriptor = null_mut();
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(sddl).as_ptr(), 1, &mut descriptor, null_mut()) } == 0 {
            return Err(Error::last("Invalid <securityDescriptor>."));
        }
        let done = unsafe { SetServiceObjectSecurity(service.0, DACL_SECURITY_INFORMATION, descriptor) };
        let error = unsafe { GetLastError() };
        unsafe { LocalFree(descriptor) };
        if done == 0 {
            return Err(Error::win32(error, "Failed to configure the security descriptor."));
        }
    }
    Ok(())
}

/// Registering a `reboot` failure action needs the right to shut the system down.
fn enable_shutdown_privilege() {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return;
        }
        let mut privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: std::mem::zeroed(), Attributes: SE_PRIVILEGE_ENABLED }],
        };
        if LookupPrivilegeValueW(null(), wide("SeShutdownPrivilege").as_ptr(), &mut privileges.Privileges[0].Luid) != 0 {
            AdjustTokenPrivileges(token, 0, &privileges, 0, null_mut(), null_mut());
        }
        CloseHandle(token);
    }
}

/// Removes the service. A running service is stopped first, unless `no_stop` asks to leave it:
/// Windows then removes it when it stops by itself.
pub fn uninstall(config: &Config, no_stop: bool, force: bool) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let access = DELETE | SERVICE_QUERY_STATUS | if no_stop { 0 } else { SERVICE_STOP | SERVICE_ENUMERATE_DEPENDENTS };
    let service = match open(&scm, &config.id, access) {
        Ok(service) => service,
        Err(e) if e.code == code::SERVICE_DOES_NOT_EXIST as i32 => {
            // nothing to remove: already uninstalled
            wlog::warn(&format!("Service '{}' does not exist.", config.label()));
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    wlog::info(&format!("Uninstalling service '{}'...", config.label()));
    if query(&service).map(|s| s.dwCurrentState != SERVICE_STOPPED).unwrap_or(false) {
        if no_stop {
            wlog::warn(&format!("Service '{}' is started. It will be removed when it stops.", config.label()));
        } else {
            stop_dependents(&scm, &service, force, "uninstall")?;
            wlog::info(&format!("Stopping service '{}'...", config.label()));
            stop_service(&service, true)?;
        }
    }
    if unsafe { DeleteService(service.0) } == 0 {
        let error = unsafe { GetLastError() };
        if error != code::SERVICE_MARKED_FOR_DELETE {
            return Err(Error::win32(error, "Failed to uninstall the service."));
        }
    }
    wlog::info(&format!("Service '{}' was uninstalled successfully.", config.label()));
    Ok(())
}

/// Waits for the service to leave `pending` and checks that it reached `wanted`.
fn wait_for(service: &Handle, pending: u32, wanted: u32, failure: &str) -> Result<()> {
    // right after a control request the old state may still be reported for a moment
    let mut grace = 20;
    loop {
        let status = query(service)?;
        if status.dwCurrentState == wanted {
            return Ok(());
        }
        if status.dwCurrentState != pending {
            if grace == 0 || status.dwCurrentState == SERVICE_STOPPED {
                let code = match status.dwWin32ExitCode {
                    0 | ERROR_SERVICE_SPECIFIC => 1,
                    code => code as i32,
                };
                return Err(Error::new(code, failure));
            }
            grace -= 1;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

const ERROR_SERVICE_SPECIFIC: u32 = 1066;
const SERVICE_INTERACTIVE_PROCESS: u32 = 0x100;
/// The standard right to delete an object.
const DELETE: u32 = 0x0001_0000;

/// The services that depend on this one and are not stopped, in the order they have to be stopped.
fn active_dependents(service: &Handle) -> Result<Vec<String>> {
    let mut needed = 0u32;
    let mut count = 0u32;
    unsafe { EnumDependentServicesW(service.0, SERVICE_ACTIVE, null_mut(), 0, &mut needed, &mut count) };
    if needed == 0 {
        return Ok(Vec::new());
    }
    // u64 elements keep the buffer aligned for the structures written into it
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let entries = buffer.as_mut_ptr() as *mut ENUM_SERVICE_STATUSW;
    if unsafe { EnumDependentServicesW(service.0, SERVICE_ACTIVE, entries, needed, &mut needed, &mut count) } == 0 {
        return Err(Error::last("Failed to list the dependent services."));
    }
    let mut names = Vec::new();
    for i in 0..count as usize {
        let name = unsafe { (*entries.add(i)).lpServiceName };
        let length = (0..).take_while(|&n| unsafe { *name.add(n) } != 0).count();
        names.push(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, length) }));
    }
    Ok(names)
}

fn start_service(service: &Handle, wait: bool) -> Result<bool> {
    if unsafe { StartServiceW(service.0, 0, null()) } == 0 {
        let error = unsafe { GetLastError() };
        if error == code::SERVICE_ALREADY_RUNNING {
            return Ok(false);
        }
        return Err(Error::win32(error, "Failed to start the service."));
    }
    if wait {
        wait_for(service, SERVICE_START_PENDING, SERVICE_RUNNING, "Failed to start the service.")?;
    }
    Ok(true)
}

fn stop_service(service: &Handle, wait: bool) -> Result<bool> {
    // A service that is still starting takes no request (error 1052 or 1061): it is asked again until it does,
    // for a minute. One that is already stopping only has to be waited for.
    let patience = Instant::now() + Duration::from_secs(60);
    loop {
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } != 0 {
            break;
        }
        let error = unsafe { GetLastError() };
        if error == code::SERVICE_NOT_ACTIVE {
            return Ok(false);
        }
        if error != code::SERVICE_CANNOT_ACCEPT_CTRL && error != code::INVALID_SERVICE_CONTROL {
            return Err(Error::win32(error, "Failed to stop the service."));
        }
        match query(service)?.dwCurrentState {
            SERVICE_STOPPED => return Ok(false),
            SERVICE_STOP_PENDING => break,
            _ if Instant::now() < patience => std::thread::sleep(Duration::from_millis(200)),
            _ => return Err(Error::win32(error, "Failed to stop the service.")),
        }
    }
    if wait {
        wait_for(service, SERVICE_STOP_PENDING, SERVICE_STOPPED, "Failed to stop the service.")?;
    }
    Ok(true)
}

pub fn start(config: &Config, no_wait: bool) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let service = open(&scm, &config.id, SERVICE_START | SERVICE_QUERY_STATUS)?;
    auto_refresh(config);
    wlog::info(&format!("Starting service '{}'...", config.label()));
    if start_service(&service, !no_wait)? {
        wlog::info(&format!("Service '{}' started successfully.", config.label()));
    } else {
        wlog::info(&format!("Service '{}' has already started.", config.label()));
    }
    Ok(())
}

/// Stops the services depending on this one, or fails when there are some and `force` is not set.
fn stop_dependents(scm: &Handle, service: &Handle, force: bool, action: &str) -> Result<Vec<String>> {
    let dependents = active_dependents(service)?;
    if !dependents.is_empty() && !force {
        return Err(Error::new(
            code::DEPENDENT_SERVICES_RUNNING as i32,
            format!("Failed to {action} the service because it has started dependent services. Specify '--force' to proceed."),
        ));
    }
    for name in &dependents {
        wlog::info(&format!("Stopping service '{name}'..."));
        stop_service(&open(scm, name, SERVICE_STOP | SERVICE_QUERY_STATUS)?, true)?;
    }
    Ok(dependents)
}

pub fn stop(config: &Config, no_wait: bool, force: bool) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let service = open(&scm, &config.id, SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS)?;
    auto_refresh(config);
    stop_dependents(&scm, &service, force, "stop")?;
    wlog::info(&format!("Stopping service '{}'...", config.label()));
    if stop_service(&service, !no_wait)? {
        wlog::info(&format!("Service '{}' stopped successfully.", config.label()));
    } else {
        wlog::info(&format!("Service '{}' has already stopped.", config.label()));
    }
    Ok(())
}

pub fn restart(config: &Config, force: bool) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let service = open(&scm, &config.id, SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS)?;
    auto_refresh(config);
    let dependents = stop_dependents(&scm, &service, force, "restart")?;
    wlog::info(&format!("Stopping service '{}'...", config.label()));
    stop_service(&service, true)?;
    wlog::info(&format!("Starting service '{}'...", config.label()));
    start_service(&service, true)?;
    // the services stopped on the way are started again, the first one stopped last
    for name in dependents.iter().rev() {
        wlog::info(&format!("Starting service '{name}'..."));
        start_service(&open(&scm, name, SERVICE_START | SERVICE_QUERY_STATUS)?, false)?;
    }
    wlog::info(&format!("Service '{}' restarted successfully.", config.label()));
    Ok(())
}

/// Checks that this process may stop and start the service, which is all `restart!` needs:
/// an account that was given these rights on the service can restart it without being an administrator.
pub fn check_restart_access(config: &Config) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    open(&scm, &config.id, SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS).map(|_| ())
}

/// Re-applies what the file says to the installed service, except the account it runs as.
pub fn refresh(config: &Config) -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let service = open(&scm, &config.id, SERVICE_ALL_ACCESS)?;
    let dependencies = multi_string(&config.depend);
    let changed = unsafe {
        ChangeServiceConfigW(
            service.0,
            SERVICE_NO_CHANGE,
            config.start_mode,
            SERVICE_NO_CHANGE,
            null(),
            null(),
            null_mut(),
            dependencies.as_ptr(),
            null(),
            null(),
            wide(&config.name).as_ptr(),
        )
    };
    if changed == 0 {
        return Err(Error::last("Failed to change the service configuration."));
    }
    apply_settings(&service, config, true)?;
    wlog::info(&format!("Service '{}' was refreshed successfully.", config.label()));
    Ok(())
}

/// Refreshes the service when the configuration file is newer than its registration.
pub fn auto_refresh(config: &Config) {
    if !config.auto_refresh {
        return;
    }
    let file = config.dir.join(format!("{}.xml", config.base_name));
    let Some(file_time) = std::fs::metadata(file).ok().map(|m| std::os::windows::fs::MetadataExt::last_write_time(&m)) else {
        return;
    };
    let Some(registered) = registration_time(&config.id) else {
        return;
    };
    if file_time > registered {
        if let Err(e) = refresh(config) {
            wlog::warn(&format!("The changed configuration could not be applied: {}", e.message));
        }
    }
}

/// When the registry key of the service was last written.
fn registration_time(id: &str) -> Option<u64> {
    let path = wide(format!("SYSTEM\\CurrentControlSet\\Services\\{id}"));
    let mut key: HKEY = null_mut();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) } != 0 {
        return None;
    }
    let mut time = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let result = unsafe {
        RegQueryInfoKeyW(
            key,
            null_mut(),
            null_mut(),
            null(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut time,
        )
    };
    unsafe { RegCloseKey(key) };
    (result == 0).then(|| ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_list() {
        let list = multi_string(&["ab".to_string(), "c".to_string()]);
        assert_eq!(list, [b'a' as u16, b'b' as u16, 0, b'c' as u16, 0, 0]);
        assert_eq!(multi_string(&[]), [0]);
    }
}
