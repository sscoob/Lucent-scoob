//! « Wi-Fi … » list in the Start menu quick settings: nearby networks through the native WLAN API
//! (wlanapi.dll, Windows Vista+), connect to saved/open/OWE networks OR save & connect to an unsaved
//! secured network directly with an inline password (`WlanSetProfile` + `WlanConnect` + ACM completion
//! notification), disconnect, and forget saved profiles (`WlanDeleteProfile`).
//!
//! Windows 11 24H2+ hides SSIDs from desktop apps that lack location access: the list call then fails
//! with ERROR_ACCESS_DENIED and the UI offers the location privacy page.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    DOT11_AUTH_ALGORITHM, DOT11_AUTH_ALGO_80211_OPEN, DOT11_AUTH_ALGO_OWE, DOT11_AUTH_ALGO_RSNA,
    DOT11_AUTH_ALGO_WPA, DOT11_AUTH_ALGO_WPA3, DOT11_AUTH_ALGO_WPA3_ENT, DOT11_AUTH_ALGO_WPA3_SAE, DOT11_AUTH_ALGO_WPA_PSK,
    DOT11_CIPHER_ALGORITHM, DOT11_CIPHER_ALGO_CCMP, DOT11_CIPHER_ALGO_GCMP_256, DOT11_CIPHER_ALGO_NONE, DOT11_CIPHER_ALGO_TKIP,
    DOT11_CIPHER_ALGO_WEP, DOT11_CIPHER_ALGO_WEP40, DOT11_CIPHER_ALGO_WEP104, DOT11_SSID, L2_NOTIFICATION_DATA,
    WLAN_AVAILABLE_NETWORK, WLAN_AVAILABLE_NETWORK_CONNECTED, WLAN_AVAILABLE_NETWORK_HAS_PROFILE, WLAN_AVAILABLE_NETWORK_LIST,
    WLAN_CONNECTION_NOTIFICATION_DATA, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST, WLAN_NOTIFICATION_SOURCE_ACM,
    WLAN_NOTIFICATION_SOURCE_NONE, WlanCloseHandle, WlanConnect, WlanDeleteProfile, WlanDisconnect, WlanEnumInterfaces,
    WlanFreeMemory, WlanGetAvailableNetworkList, WlanGetProfile, WlanOpenHandle, WlanReasonCodeToString,
    WlanRegisterNotification, WlanScan, WlanSetProfile, wlan_connection_mode_profile, wlan_connection_mode_temporary_profile,
    wlan_interface_state_connected, wlan_interface_state_not_ready, wlan_notification_acm_connection_complete,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use super::{from_wide, wide};

const ERROR_ACCESS_DENIED: u32 = 5;
const CONNECT_WAIT: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WifiNetwork {
    pub ssid: String,
    /// 0..=100 (Windows' link quality).
    pub signal: u32,
    pub secured: bool,
    pub connected: bool,
    /// Windows has a saved profile: one click connects.
    pub saved: bool,
    /// "open" (open or OWE Enhanced Open), "psk" (WPA/WPA2/WPA3 passphrase), or "enterprise" (802.1X).
    pub security: &'static str,
}

/// One client handle + the best active wireless interface; closed on drop.
struct Wlan {
    handle: HANDLE,
    interface: GUID,
}

impl Wlan {
    fn open() -> Result<Wlan, String> {
        unsafe {
            let mut version = 0u32;
            let mut handle = HANDLE::default();
            let code = WlanOpenHandle(2, None, &mut version, &mut handle);
            if code != 0 {
                return Err(format!("the WLAN service is not running ({code})"));
            }
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            let code = WlanEnumInterfaces(handle, None, &mut list);
            let interface = if code == 0 && !list.is_null() && (*list).dwNumberOfItems > 0 {
                let infos = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), (*list).dwNumberOfItems as usize);
                infos
                    .iter()
                    .find(|i| i.isState == wlan_interface_state_connected)
                    .or_else(|| infos.iter().find(|i| i.isState != wlan_interface_state_not_ready))
                    .or_else(|| infos.first())
                    .map(|i| i.InterfaceGuid)
            } else {
                None
            };
            if !list.is_null() {
                WlanFreeMemory(list as *const _);
            }
            match interface {
                Some(interface) => Ok(Wlan { handle, interface }),
                None => {
                    WlanCloseHandle(handle, None);
                    Err("no Wi-Fi adapter".into())
                }
            }
        }
    }

    fn networks(&self) -> Result<Vec<WLAN_AVAILABLE_NETWORK>, String> {
        unsafe {
            let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
            let code = WlanGetAvailableNetworkList(self.handle, &self.interface, 0, None, &mut list);
            if code == ERROR_ACCESS_DENIED {
                return Err("location".into());
            }
            if code != 0 || list.is_null() {
                return Err(format!("network list failed ({code})"));
            }
            let n = (*list).dwNumberOfItems as usize;
            let items = std::slice::from_raw_parts((*list).Network.as_ptr(), n).to_vec();
            WlanFreeMemory(list as *const _);
            Ok(items)
        }
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        unsafe {
            WlanCloseHandle(self.handle, None);
        }
    }
}

fn ssid_bytes(n: &WLAN_AVAILABLE_NETWORK) -> &[u8] {
    let len = (n.dot11Ssid.uSSIDLength as usize).min(32);
    &n.dot11Ssid.ucSSID[..len]
}

fn ssid_of(n: &WLAN_AVAILABLE_NETWORK) -> String {
    String::from_utf8_lossy(ssid_bytes(n)).into_owned()
}

fn is_wep(cipher: DOT11_CIPHER_ALGORITHM) -> bool {
    cipher == DOT11_CIPHER_ALGO_WEP || cipher == DOT11_CIPHER_ALGO_WEP40 || cipher == DOT11_CIPHER_ALGO_WEP104
}

fn security_kind(secured: bool, auth: DOT11_AUTH_ALGORITHM, cipher: DOT11_CIPHER_ALGORITHM) -> &'static str {
    if !secured || auth == DOT11_AUTH_ALGO_OWE {
        return "open";
    }
    if auth == DOT11_AUTH_ALGO_80211_OPEN {
        return if is_wep(cipher) { "psk" } else { "open" };
    }
    if auth == DOT11_AUTH_ALGO_RSNA
        || auth == DOT11_AUTH_ALGO_WPA
        || auth == DOT11_AUTH_ALGO_WPA3
        || auth == DOT11_AUTH_ALGO_WPA3_ENT
    {
        return "enterprise";
    }
    "psk"
}

fn security_rank(s: &str) -> u8 {
    match s {
        "enterprise" => 2,
        "psk" => 1,
        _ => 0,
    }
}

/// One row per SSID (Windows lists a network once per profile plus once bare): the connected / saved
/// entry wins, then the best signal. Hidden networks (empty SSID) are dropped. Connected first, then signal.
pub fn merge(raw: Vec<WifiNetwork>) -> Vec<WifiNetwork> {
    let mut out: Vec<WifiNetwork> = Vec::new();
    for n in raw.into_iter().filter(|n| !n.ssid.is_empty()) {
        match out.iter_mut().find(|o| o.ssid == n.ssid) {
            Some(o) => {
                o.connected |= n.connected;
                o.saved |= n.saved;
                o.secured |= n.secured;
                o.signal = o.signal.max(n.signal);
                if security_rank(n.security) > security_rank(o.security) {
                    o.security = n.security;
                }
            }
            None => out.push(n),
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.signal.cmp(&a.signal)).then(a.ssid.cmp(&b.ssid)));
    out
}

/// Nearby networks. `rescan` asks the adapter for a fresh scan (results land a few seconds later; the UI
/// lists again then).
pub fn list(rescan: bool) -> Result<Vec<WifiNetwork>, String> {
    let wlan = Wlan::open()?;
    if rescan {
        unsafe {
            WlanScan(wlan.handle, &wlan.interface, None, None, None);
        }
    }
    let raw = wlan
        .networks()?
        .iter()
        .map(|n| {
            let secured = n.bSecurityEnabled.as_bool();
            let security = security_kind(secured, n.dot11DefaultAuthAlgorithm, n.dot11DefaultCipherAlgorithm);
            WifiNetwork {
                ssid: ssid_of(n),
                signal: n.wlanSignalQuality.min(100),
                secured: security != "open",
                connected: n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
                saved: n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0,
                security,
            }
        })
        .collect();
    Ok(merge(raw))
}

/// XML-escape an SSID or passphrase for a Windows WLANProfile XML document.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

/// Build a Windows `WLANProfile` XML string for open, OWE, WPA-PSK, WPA2-PSK, or WPA3-SAE networks.
pub fn build_profile_xml(
    ssid: &str,
    raw_ssid: &[u8],
    auth: DOT11_AUTH_ALGORITHM,
    cipher: DOT11_CIPHER_ALGORITHM,
    password: Option<&str>,
) -> Result<String, String> {
    let wep = is_wep(cipher);
    let kind = security_kind(password.is_some() || auth != DOT11_AUTH_ALGO_80211_OPEN || wep, auth, cipher);
    if kind == "enterprise" {
        return Err("enterprise".into());
    }
    let (auth_str, needs_key, wpa3_transition) = if auth == DOT11_AUTH_ALGO_OWE {
        ("OWE", false, false)
    } else if auth == DOT11_AUTH_ALGO_80211_OPEN && wep {
        ("open", true, false)
    } else if auth == DOT11_AUTH_ALGO_80211_OPEN && password.is_none() {
        ("open", false, false)
    } else if auth == DOT11_AUTH_ALGO_WPA3_SAE {
        ("WPA3SAE", true, true)
    } else if auth == DOT11_AUTH_ALGO_WPA_PSK {
        ("WPAPSK", true, false)
    } else {
        ("WPA2PSK", true, false)
    };

    let enc_str = if !needs_key {
        if auth == DOT11_AUTH_ALGO_OWE { "AES" } else { "none" }
    } else if cipher == DOT11_CIPHER_ALGO_TKIP {
        "TKIP"
    } else if cipher == DOT11_CIPHER_ALGO_GCMP_256 {
        "GCMP256"
    } else if wep {
        "WEP"
    } else if cipher == DOT11_CIPHER_ALGO_NONE {
        "none"
    } else {
        let _ = DOT11_CIPHER_ALGO_CCMP;
        "AES"
    };

    let escaped_ssid = xml_escape(ssid);
    let hex_ssid = hex_encode(raw_ssid);
    let ssid_name_tag = if std::str::from_utf8(raw_ssid).is_ok() {
        format!("<name>{escaped_ssid}</name>")
    } else {
        String::new()
    };
    let mode = if needs_key { "auto" } else { "manual" };
    let transition_tag = if wpa3_transition {
        "<transitionMode xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v4\">true</transitionMode>"
    } else {
        ""
    };
    let shared_key = if needs_key {
        let pw = password.ok_or_else(|| "password".to_string())?;
        if enc_str != "WEP" && pw.len() < 8 {
            return Err("Wi-Fi password must be at least 8 characters".into());
        }
        let key_type = if enc_str == "WEP" { "networkKey" } else { "passPhrase" };
        format!(
            "<sharedKey><keyType>{key_type}</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>",
            xml_escape(pw)
        )
    } else {
        String::new()
    };

    Ok(format!(
        "<?xml version=\"1.0\"?>\
         <WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\">\
           <name>{escaped_ssid}</name>\
           <SSIDConfig><SSID><hex>{hex_ssid}</hex>{ssid_name_tag}</SSID></SSIDConfig>\
           <connectionType>ESS</connectionType>\
           <connectionMode>{mode}</connectionMode>\
           <MSM><security>\
             <authEncryption>\
               <authentication>{auth_str}</authentication>\
               <encryption>{enc_str}</encryption>\
               <useOneX>false</useOneX>\
               {transition_tag}\
             </authEncryption>\
             {shared_key}\
           </security></MSM>\
         </WLANProfile>"
    ))
}

struct AcmWaiter {
    interface: GUID,
    target_ssid: String,
    result: Mutex<Option<Result<(), u32>>>,
    cvar: Condvar,
}

/// RAII guard: unregisters the WLAN ACM notification callback BEFORE `waiter` drops (even on unwind).
struct AcmRegistration {
    handle: HANDLE,
    active: bool,
}

impl Drop for AcmRegistration {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = WlanRegisterNotification(self.handle, WLAN_NOTIFICATION_SOURCE_NONE, true, None, None, None, None);
            }
        }
    }
}

unsafe extern "system" fn acm_callback(data: *mut L2_NOTIFICATION_DATA, context: *mut core::ffi::c_void) {
    if data.is_null() || context.is_null() {
        return;
    }
    let data = unsafe { &*data };
    if data.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM {
        return;
    }
    // Wait for `connection_complete` (the true terminal ACM event): `connection_attempt_fail` fires
    // per individual BSSID/band attempt while Windows is still trying other APs on dual-band networks.
    let complete = wlan_notification_acm_connection_complete.0 as u32;
    if data.NotificationCode != complete {
        return;
    }
    if data.pData.is_null() || (data.dwDataSize as usize) < std::mem::size_of::<WLAN_CONNECTION_NOTIFICATION_DATA>() {
        return;
    }
    let info = unsafe { &*(data.pData as *const WLAN_CONNECTION_NOTIFICATION_DATA) };
    let waiter = unsafe { &*(context as *const AcmWaiter) };
    if data.InterfaceGuid != waiter.interface {
        return;
    }
    let len = (info.dot11Ssid.uSSIDLength as usize).min(32);
    let ssid = String::from_utf8_lossy(&info.dot11Ssid.ucSSID[..len]);
    if ssid != waiter.target_ssid {
        return;
    }
    let outcome = if info.wlanReasonCode == 0 { Ok(()) } else { Err(info.wlanReasonCode) };
    let mut slot = waiter.result.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(outcome);
        waiter.cvar.notify_all();
    }
}

fn reason_message(code: u32, with_password: bool) -> String {
    let mut buf = [0u16; 256];
    let text = unsafe {
        if WlanReasonCodeToString(code, &mut buf, None) == 0 {
            from_wide(&buf).trim().to_string()
        } else {
            String::new()
        }
    };
    if with_password {
        if text.is_empty() {
            "Incorrect password or connection rejected".into()
        } else {
            format!("Couldn't connect: {text}")
        }
    } else if text.is_empty() {
        format!("Connection failed ({code})")
    } else {
        text
    }
}

fn read_saved_profile_xml(wlan: &Wlan, name: &str) -> Option<String> {
    let name_w = wide(name);
    let mut xml_ptr = PWSTR::null();
    let code = unsafe { WlanGetProfile(wlan.handle, &wlan.interface, PCWSTR(name_w.as_ptr()), None, &mut xml_ptr, None, None) };
    if code != 0 || xml_ptr.is_null() {
        return None;
    }
    let xml = unsafe { xml_ptr.to_string().ok() };
    unsafe { WlanFreeMemory(xml_ptr.0 as *const _) };
    xml
}

/// Connect to `ssid`:
/// - Saved profile (no password needed), OR
/// - Open / OWE Enhanced Open network via temporary profile, OR
/// - Unsaved WPA/WPA2/WPA3-PSK network with inline `password` (`WlanSetProfile` + `WlanConnect`),
///   waiting for Windows ACM completion and restoring or deleting the profile on wrong password.
pub fn connect(ssid: &str, password: Option<&str>) -> Result<(), String> {
    let wlan = Wlan::open()?;
    let all = wlan.networks()?;
    let matching: Vec<&WLAN_AVAILABLE_NETWORK> = all.iter().filter(|n| ssid_of(n) == ssid).collect();
    // Pick the strongest/highest-security/connected/saved entry consistently with `merge()`.
    let first = *matching
        .iter()
        .max_by_key(|n| {
            let connected = n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0;
            let saved = n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0;
            let sec = security_rank(security_kind(n.bSecurityEnabled.as_bool(), n.dot11DefaultAuthAlgorithm, n.dot11DefaultCipherAlgorithm));
            (connected, saved, sec, n.wlanSignalQuality)
        })
        .ok_or("this network is out of range")?;
    let existing_profile = matching
        .iter()
        .find(|n| n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0)
        .map(|n| from_wide(&n.strProfileName))
        .filter(|s| !s.is_empty());

    let mut created_profile: Option<String> = None;
    let mut backup_xml: Option<String> = None;
    let (mode, profile_or_xml) = if let Some(pw) = password.filter(|p| !p.is_empty()) {
        let xml = build_profile_xml(ssid, ssid_bytes(first), first.dot11DefaultAuthAlgorithm, first.dot11DefaultCipherAlgorithm, Some(pw))?;
        backup_xml = read_saved_profile_xml(&wlan, ssid);
        let xml_w = wide(&xml);
        let mut reason = 0u32;
        let code = unsafe { WlanSetProfile(wlan.handle, &wlan.interface, 0, PCWSTR(xml_w.as_ptr()), None, true, None, &mut reason) };
        if code != 0 {
            return Err(if reason != 0 {
                reason_message(reason, true)
            } else {
                format!("Could not save Wi-Fi profile ({code})")
            });
        }
        if backup_xml.is_none() {
            created_profile = Some(ssid.to_string());
        }
        (wlan_connection_mode_profile, ssid.to_string())
    } else if let Some(name) = existing_profile {
        (wlan_connection_mode_profile, name)
    } else {
        let kind = security_kind(first.bSecurityEnabled.as_bool(), first.dot11DefaultAuthAlgorithm, first.dot11DefaultCipherAlgorithm);
        if kind == "enterprise" {
            return Err("enterprise".into());
        }
        if kind != "open" {
            return Err("password".into());
        }
        let xml = build_profile_xml(ssid, ssid_bytes(first), first.dot11DefaultAuthAlgorithm, first.dot11DefaultCipherAlgorithm, None)?;
        (wlan_connection_mode_temporary_profile, xml)
    };

    // Wait for real Windows ACM completion instead of returning immediately on async start.
    // `waiter` is declared before `reg`, so Rust's LIFO drop order guarantees `AcmRegistration`
    // unregisters the callback before `waiter` is freed, even on unwind.
    let waiter = Box::new(AcmWaiter {
        interface: wlan.interface,
        target_ssid: ssid.to_string(),
        result: Mutex::new(None),
        cvar: Condvar::new(),
    });
    let waiter_ptr = &*waiter as *const AcmWaiter as *const core::ffi::c_void;
    let reg_code = unsafe {
        WlanRegisterNotification(
            wlan.handle,
            WLAN_NOTIFICATION_SOURCE_ACM,
            true,
            Some(acm_callback),
            Some(waiter_ptr),
            None,
            None,
        )
    };
    let reg = AcmRegistration { handle: wlan.handle, active: reg_code == 0 };

    let text = wide(&profile_or_xml);
    let mut dot11: DOT11_SSID = first.dot11Ssid;
    let params = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: mode,
        strProfile: PCWSTR(text.as_ptr()),
        pDot11Ssid: &mut dot11,
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: first.dot11BssType,
        dwFlags: 0,
    };
    let start_code = unsafe { WlanConnect(wlan.handle, &wlan.interface, &params, None) };
    let outcome = if start_code != 0 {
        Err(format!("Windows refused the connection ({start_code})"))
    } else if !reg.active {
        Ok(())
    } else {
        let deadline = Instant::now() + CONNECT_WAIT;
        let mut slot = waiter.result.lock().unwrap_or_else(|e| e.into_inner());
        while slot.is_none() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let (guard, timeout) = waiter.cvar.wait_timeout(slot, rem).unwrap_or_else(|e| e.into_inner());
            slot = guard;
            if timeout.timed_out() {
                break;
            }
        }
        match *slot {
            Some(Ok(())) => Ok(()),
            Some(Err(reason)) => Err(reason_message(reason, password.is_some())),
            None => {
                // Check live list once on timeout in case ACM completed before hook or silently succeeded.
                let connected_now = wlan
                    .networks()
                    .map(|list| list.iter().any(|n| ssid_of(n) == ssid && n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0))
                    .unwrap_or(false);
                if connected_now {
                    Ok(())
                } else {
                    Err(if password.is_some() {
                        "Incorrect password or connection timed out".into()
                    } else {
                        "Connection timed out".into()
                    })
                }
            }
        }
    };

    drop(reg);
    drop(waiter);

    if outcome.is_err() {
        if let Some(prev_xml) = backup_xml {
            let xml_w = wide(&prev_xml);
            let mut reason = 0u32;
            unsafe {
                let _ = WlanSetProfile(wlan.handle, &wlan.interface, 0, PCWSTR(xml_w.as_ptr()), None, true, None, &mut reason);
            }
        } else if let Some(profile_name) = created_profile {
            let name_w = wide(&profile_name);
            unsafe {
                let _ = WlanDeleteProfile(wlan.handle, &wlan.interface, PCWSTR(name_w.as_ptr()), None);
            }
        }
    }
    outcome
}

pub fn disconnect() -> Result<(), String> {
    let wlan = Wlan::open()?;
    let code = unsafe { WlanDisconnect(wlan.handle, &wlan.interface, None) };
    if code == 0 { Ok(()) } else { Err(format!("disconnect failed ({code})")) }
}

/// Remove every saved Windows Wi-Fi profile matching `ssid` (handles duplicate profiles like `"Home 2"`).
pub fn forget(ssid: &str) -> Result<(), String> {
    let wlan = Wlan::open()?;
    let mut names: Vec<String> = wlan
        .networks()
        .ok()
        .map(|list| {
            list.into_iter()
                .filter(|n| ssid_of(n) == ssid && n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0)
                .map(|n| from_wide(&n.strProfileName))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        names.push(ssid.to_string());
    }
    names.sort();
    names.dedup();
    let mut deleted = false;
    let mut last_err = 0u32;
    for profile_name in names {
        let name_w = wide(&profile_name);
        let code = unsafe { WlanDeleteProfile(wlan.handle, &wlan.interface, PCWSTR(name_w.as_ptr()), None) };
        if code == 0 {
            deleted = true;
        } else {
            last_err = code;
        }
    }
    if deleted { Ok(()) } else { Err(format!("forget failed ({last_err})")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(ssid: &str, signal: u32, connected: bool, saved: bool) -> WifiNetwork {
        WifiNetwork { ssid: ssid.into(), signal, secured: true, connected, saved, security: "psk" }
    }

    #[test]
    fn duplicate_ssids_merge_and_the_connected_one_leads() {
        let out = merge(vec![
            n("Cafe", 40, false, false),
            n("Home", 70, false, true),
            n("Home", 72, true, false),
            n("", 99, false, false),
            n("Cafe", 55, false, false),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], n("Home", 72, true, true));
        assert_eq!(out[1], n("Cafe", 55, false, false));
    }

    #[test]
    fn ssids_are_escaped_in_the_open_profile() {
        assert_eq!(xml_escape("A&B <\"x'>"), "A&amp;B &lt;&quot;x&apos;&gt;");
    }

    #[test]
    fn profile_xml_covers_wpa2_wpa3_owe_and_rejects_short_keys() {
        use windows::Win32::NetworkManagement::WiFi::DOT11_AUTH_ALGO_RSNA_PSK;
        let wpa2 = build_profile_xml("Home&5G", b"Home&5G", DOT11_AUTH_ALGO_RSNA_PSK, DOT11_CIPHER_ALGO_CCMP, Some("secret<123>")).unwrap();
        assert!(wpa2.contains("<authentication>WPA2PSK</authentication>"));
        assert!(wpa2.contains("<encryption>AES</encryption>"));
        assert!(wpa2.contains("<hex>486F6D65263547</hex>"));
        assert!(wpa2.contains("<keyMaterial>secret&lt;123&gt;</keyMaterial>"));

        let wpa3 = build_profile_xml("Wifi6", b"Wifi6", DOT11_AUTH_ALGO_WPA3_SAE, DOT11_CIPHER_ALGO_CCMP, Some("longpassphrase")).unwrap();
        assert!(wpa3.contains("<authentication>WPA3SAE</authentication>"));
        assert!(wpa3.contains("transitionMode"));

        let owe = build_profile_xml("PublicOWE", b"PublicOWE", DOT11_AUTH_ALGO_OWE, DOT11_CIPHER_ALGO_CCMP, None).unwrap();
        assert!(owe.contains("<authentication>OWE</authentication>"));
        assert!(!owe.contains("<sharedKey>"));

        assert!(build_profile_xml("Home", b"Home", DOT11_AUTH_ALGO_RSNA_PSK, DOT11_CIPHER_ALGO_CCMP, Some("short")).is_err());
        assert_eq!(build_profile_xml("Corp", b"Corp", DOT11_AUTH_ALGO_RSNA, DOT11_CIPHER_ALGO_CCMP, Some("longpassphrase")).unwrap_err(), "enterprise");

        // WEP Open-System must require a key and emit <authentication>open</authentication><encryption>WEP</encryption>.
        assert_eq!(security_kind(true, DOT11_AUTH_ALGO_80211_OPEN, DOT11_CIPHER_ALGO_WEP), "psk");
        let wep = build_profile_xml("OldRouter", b"OldRouter", DOT11_AUTH_ALGO_80211_OPEN, DOT11_CIPHER_ALGO_WEP, Some("12345")).unwrap();
        assert!(wep.contains("<authentication>open</authentication>"));
        assert!(wep.contains("<encryption>WEP</encryption>"));
        assert!(wep.contains("<keyType>networkKey</keyType>"));

        // Non-UTF-8 SSIDs omit <name> inside <SSID> so Windows schema validation succeeds via <hex>.
        let non_utf8 = build_profile_xml("Caf\u{FFFD}", b"Caf\xE9", DOT11_AUTH_ALGO_RSNA_PSK, DOT11_CIPHER_ALGO_CCMP, Some("longpassphrase")).unwrap();
        assert!(non_utf8.contains("<SSID><hex>436166E9</hex></SSID>"));
    }
}
