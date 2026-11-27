//! The account a service runs as: which ones need a password, the right to log on as a service,
//! and reading a password without putting it on a command line.

use std::io::{BufRead, Write};
use std::ptr::null;

use windows_sys::Win32::Security::Authentication::Identity::{
    LsaAddAccountRights, LsaClose, LsaNtStatusToWinError, LsaOpenPolicy, LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING,
};
use windows_sys::Win32::Security::Credentials::{CredUIPromptForCredentialsW, CREDUI_INFOW};
use windows_sys::Win32::Security::LookupAccountNameW;
use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, STD_INPUT_HANDLE};

use crate::util::{wide, Error, Result};

/// The account given to `install`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Credentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

/// The accounts Windows provides for services. They have no password.
pub fn is_built_in(name: &str) -> bool {
    let name = name.strip_prefix(".\\").unwrap_or(name);
    ["LocalSystem", "NT AUTHORITY\\System", "NT AUTHORITY\\LocalService", "NT AUTHORITY\\NetworkService"]
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
}

/// The name to register for an account, None for LocalSystem (the default of Windows).
/// The built-in accounts are accepted without their `NT AUTHORITY` prefix.
pub fn canonical(name: &str) -> Option<String> {
    let bare = name.strip_prefix(".\\").unwrap_or(name).to_ascii_lowercase();
    match bare.strip_prefix("nt authority\\").unwrap_or(&bare) {
        "localsystem" | "system" => None,
        "localservice" | "local service" => Some("NT AUTHORITY\\LocalService".to_string()),
        "networkservice" | "network service" => Some("NT AUTHORITY\\NetworkService".to_string()),
        _ => Some(name.to_string()),
    }
}

/// Built-in, managed (`name$`) and virtual accounts are installed without a password.
pub fn needs_password(name: &str) -> bool {
    // the short names of the built-in accounts count as well: `LocalService`, `System`...
    canonical(name).is_some_and(|name| !(is_built_in(&name) || name.ends_with('$') || is_virtual(&name)))
}

/// `NT SERVICE\name`: the account Windows makes for each service. It may log on as a service by nature.
pub fn is_virtual(name: &str) -> bool {
    name.to_ascii_uppercase().starts_with("NT SERVICE\\")
}

/// Reads one line from standard input: the password, without its line ending.
/// An empty line is an empty password; no line at all (input closed) is an error.
pub fn read_line() -> Result<String> {
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line).map_err(|e| Error::config(format!("Cannot read the standard input: {e}")))?;
    if read == 0 {
        return Err(Error::config("Nothing to read on the standard input."));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Asks a question on the console and reads the answer, not shown while typed when `secret` is set.
pub fn prompt(question: &str, secret: bool) -> Result<String> {
    let mut stderr = std::io::stderr();
    let _ = write!(stderr, "{question}");
    let _ = stderr.flush();

    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut mode = 0;
    let console = unsafe { GetConsoleMode(input, &mut mode) } != 0;
    if console && secret {
        unsafe { SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT) };
    }
    let answer = read_line();
    if console && secret {
        unsafe { SetConsoleMode(input, mode) };
        let _ = writeln!(stderr);
    }
    answer
}

/// Asks for the account in the credentials dialog of Windows. Returns the user name and the password.
/// Fails with 1223 when the dialog is cancelled.
pub fn prompt_dialog(service: &str, username: Option<&str>) -> Result<(String, String)> {
    const GENERIC_CREDENTIALS: u32 = 0x40000;
    const ALWAYS_SHOW_UI: u32 = 0x80;
    const DO_NOT_PERSIST: u32 = 0x2;
    const NAME_SIZE: usize = 514;
    const PASSWORD_SIZE: usize = 257;

    let mut name = vec![0u16; NAME_SIZE];
    for (slot, unit) in name.iter_mut().take(NAME_SIZE - 1).zip(username.unwrap_or("").encode_utf16()) {
        *slot = unit;
    }
    let mut password = vec![0u16; PASSWORD_SIZE];
    let caption = wide("Service account");
    let message = wide(format!("Enter the account the service '{service}' runs as."));
    let target = wide(format!("winsv:{service}"));
    let info = CREDUI_INFOW {
        cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32,
        hwndParent: std::ptr::null_mut(),
        pszMessageText: message.as_ptr(),
        pszCaptionText: caption.as_ptr(),
        hbmBanner: std::ptr::null_mut(),
    };
    let mut save = 0;
    let result = unsafe {
        CredUIPromptForCredentialsW(
            &info,
            target.as_ptr(),
            null(),
            0,
            name.as_mut_ptr(),
            NAME_SIZE as u32,
            password.as_mut_ptr(),
            PASSWORD_SIZE as u32,
            &mut save,
            GENERIC_CREDENTIALS | ALWAYS_SHOW_UI | DO_NOT_PERSIST,
        )
    };
    if result != 0 {
        return Err(Error::win32(result, "No account was given for the service."));
    }
    let text = |buffer: &[u16]| String::from_utf16_lossy(&buffer[..buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len())]);
    let answer = (text(&name), text(&password));
    password.fill(0);
    Ok(answer)
}

/// Gives the account the right to log on as a service, which it needs to run one.
pub fn grant_service_logon(name: &str) -> Result<()> {
    // `.\name` is how a local account is written for a service, the lookup wants the bare name
    let lookup = wide(name.strip_prefix(".\\").unwrap_or(name));
    let mut sid = vec![0u8; 256];
    let mut sid_size = sid.len() as u32;
    let mut domain = vec![0u16; 512];
    let mut domain_size = domain.len() as u32;
    let mut kind = 0;
    let found = unsafe {
        LookupAccountNameW(null(), lookup.as_ptr(), sid.as_mut_ptr() as _, &mut sid_size, domain.as_mut_ptr(), &mut domain_size, &mut kind)
    };
    if found == 0 {
        return Err(Error::last(&format!("The account '{name}' was not found.")));
    }

    let attributes: LSA_OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    let mut policy: LSA_HANDLE = unsafe { std::mem::zeroed() };
    const POLICY_CREATE_ACCOUNT: u32 = 0x10;
    const POLICY_LOOKUP_NAMES: u32 = 0x800;
    let status = unsafe { LsaOpenPolicy(null(), &attributes, POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES, &mut policy) };
    if status != 0 {
        return Err(Error::win32(unsafe { LsaNtStatusToWinError(status) }, "Failed to open the local security policy."));
    }

    let mut right: Vec<u16> = "SeServiceLogonRight".encode_utf16().collect();
    let right_name = LSA_UNICODE_STRING {
        Length: (right.len() * 2) as u16,
        MaximumLength: (right.len() * 2) as u16,
        Buffer: right.as_mut_ptr(),
    };
    let status = unsafe { LsaAddAccountRights(policy, sid.as_mut_ptr() as _, &right_name, 1) };
    unsafe { LsaClose(policy) };
    if status != 0 {
        return Err(Error::win32(
            unsafe { LsaNtStatusToWinError(status) },
            &format!("Failed to give '{name}' the right to log on as a service."),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts() {
        assert!(is_built_in("LocalSystem") && is_built_in("nt authority\\localservice") && is_built_in(".\\LocalSystem"));
        assert!(!is_built_in("corp\\bob"));
        assert_eq!(canonical("LocalSystem"), None);
        assert_eq!(canonical("nt authority\\system"), None);
        assert_eq!(canonical("networkservice").as_deref(), Some("NT AUTHORITY\\NetworkService"));
        assert_eq!(canonical("NT AUTHORITY\\LocalService").as_deref(), Some("NT AUTHORITY\\LocalService"));
        assert_eq!(canonical("corp\\bob").as_deref(), Some("corp\\bob"));
        assert!(needs_password("corp\\bob") && needs_password(".\\bob"));
        assert!(!needs_password("NT AUTHORITY\\NetworkService") && !needs_password("corp\\gmsa$") && !needs_password("NT SERVICE\\app"));
        assert!(!needs_password("LocalService") && !needs_password("network service") && !needs_password("System"));
    }
}
