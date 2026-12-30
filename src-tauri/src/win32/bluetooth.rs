//! « Bluetooth … » list (Start menu quick settings, Quick Toggles flyout): paired Bluetooth Classic and LE devices with
//! their connection state and kind, inline connect / disconnect (audio via `KSPROPSETID_BtAudio` `IKsControl`
//! ONESHOT_RECONNECT / ONESHOT_DISCONNECT + Classic service-state fallback), inline custom pairing with PIN /
//! confirm-PIN prompts (`DeviceInformationCustomPairing`), and inline unpair (`UnpairAsync` / `BluetoothRemoveDevice`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationKind, DevicePairingKinds, DevicePairingRequestedEventArgs, DevicePairingResultStatus,
    DeviceUnpairingResultStatus,
};
use windows::Foundation::{IReference, TypedEventHandler};
use windows::Win32::Devices::Bluetooth::{
    BLUETOOTH_ADDRESS, BLUETOOTH_ADDRESS_0, BLUETOOTH_DEVICE_INFO, BLUETOOTH_SERVICE_ENABLE,
    BluetoothEnumerateInstalledServices, BluetoothRemoveDevice, BluetoothSetServiceState,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_UNPLUGGED, IDeviceTopology, IMMDeviceEnumerator, IPart, MMDeviceEnumerator, eAll,
};
use windows::Win32::Media::KernelStreaming::{IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSPROPERTY_TYPE_GET};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::core::{GUID, HSTRING, IInspectable, Interface, PCWSTR};
use windows_collections::{IIterable, IMapView};

/// Unpaired Bluetooth Classic and LE association endpoints (nearby devices).
const NEARBY_AQS: &str = "(System.Devices.Aep.ProtocolId:=\"{e0cbf06c-cd8b-4647-bb8a-263b43f0f974}\" OR System.Devices.Aep.ProtocolId:=\"{bb7bb05e-5972-42b5-94fc-76eaa7084d49}\") AND System.Devices.Aep.IsPaired:=System.StructuredQueryType.Boolean#False";
/// Paired devices' own device nodes (Classic `BTHENUM\Dev_…`, LE `BTHLE\Dev_…`; their service children are excluded).
const PAIRED_AQS: &str = r#"System.Devices.DeviceInstanceId:~<"BTHENUM\DEV_" OR System.Devices.DeviceInstanceId:~<"BTHLE\DEV_""#;
/// DEVPKEY_Bluetooth device-node properties: connected now, Classic class of device, container ID.
const NODE_CONNECTED: &str = "{83DA6326-97A6-4088-9453-A1923F573B29} 15";
const NODE_COD: &str = "{2BD67D8B-8BEB-48D5-87E0-6CDA3428040A} 10";
const NODE_CONTAINER: &str = "System.Devices.ContainerId";
const COD_MAJOR: &str = "System.Devices.Aep.Bluetooth.Cod.Major";
const LE_CATEGORY: &str = "System.Devices.Aep.Bluetooth.Le.Appearance.Category";

/// `KSPROPSETID_BtAudio` from Windows SDK `ksmedia.h` (verified against 10.0.26100.0).
const KSPROPSETID_BTAUDIO: GUID = GUID::from_u128(0x7fa06c40_b8f6_4c7e_8556_e8c33a12e54d);
const KSPROPERTY_ONESHOT_RECONNECT: u32 = 0;
const KSPROPERTY_ONESHOT_DISCONNECT: u32 = 1;

/// `PKEY_Device_ContainerId` (`{8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C}`, pid 2).
const PKEY_DEVICE_CONTAINER_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c),
    pid: 2,
};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BtDevice {
    pub id: String,
    pub name: String,
    /// "audio" | "mouse" | "keyboard" | "phone" | "controller" | "computer" | "other".
    pub kind: &'static str,
    pub connected: bool,
    /// false = seen nearby, not paired yet.
    pub paired: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PairPromptPayload {
    kind: &'static str,
    name: String,
    pin: Option<String>,
}

/// Active interactive pairing attempt (at most one at a time, tagged with a monotonic generation).
struct ActivePair {
    pair_gen: u64,
    reply: Option<mpsc::Sender<(bool, Option<String>)>>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
    cancelled: bool,
}

static PAIR_GEN: AtomicU64 = AtomicU64::new(0);
static PAIR_STATE: Lazy<Mutex<Option<ActivePair>>> = Lazy::new(|| Mutex::new(None));

/// Bluetooth Classic major device class (Cod bits 8..12) + LE appearance category -> icon kind; the
/// name separates keyboards / mice / gamepads, which share the peripheral class.
pub fn kind_of(cod_major: Option<u16>, le_category: Option<u16>, name: &str) -> &'static str {
    let lower = name.to_lowercase();
    let named = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    match (cod_major, le_category) {
        (Some(4), _) => "audio",
        (Some(2), _) => "phone",
        (Some(1), _) => "computer",
        (Some(5), _) if named(&["keyboard", "clavier", "keys"]) => "keyboard",
        (Some(5), _) if named(&["controller", "gamepad", "manette", "xbox", "dualsense", "dualshock", "joy"]) => "controller",
        (Some(5), _) => "mouse",
        // LE appearance categories (Bluetooth Assigned Numbers): 15 HID, 1 phone, 2 computer, 33 audio sink, 37 earbud…
        (_, Some(15)) if named(&["keyboard", "clavier", "keys"]) => "keyboard",
        (_, Some(15)) if named(&["controller", "gamepad", "manette", "xbox"]) => "controller",
        (_, Some(15)) => "mouse",
        (_, Some(1)) => "phone",
        (_, Some(2)) => "computer",
        (_, Some(33..=37)) => "audio",
        _ if named(&["buds", "airpods", "headphone", "headset", "casque", "speaker", "enceinte", "earbuds", "wh-", "wf-"]) => "audio",
        _ if named(&["controller", "gamepad", "manette", "xbox", "dualsense"]) => "controller",
        _ => "other",
    }
}

fn prop<T: windows::core::RuntimeType + 'static>(map: &IMapView<HSTRING, IInspectable>, key: &str) -> Option<T> {
    let value = map.Lookup(&HSTRING::from(key)).ok()?;
    value.cast::<IReference<T>>().ok()?.Value().ok()
}

fn keys(keys: &[&str]) -> IIterable<HSTRING> {
    IIterable::<HSTRING>::from(keys.iter().map(|k| HSTRING::from(*k)).collect::<Vec<_>>())
}

/// Deduplicate dual-mode Classic + LE entries using hardware identity (`ContainerId` or 48-bit MAC)
/// so two distinct identically named devices stay separate while Classic + LE nodes for the SAME
/// headset merge cleanly (connected first, then known kind, then Classic `BTHENUM` over LE `BTHLE`).
pub fn tidy_entries(entries: Vec<(BtDevice, Option<String>)>) -> Vec<BtDevice> {
    let is_classic = |id: &str| id.to_ascii_uppercase().starts_with("BTHENUM\\");
    let mut ranked: Vec<(BtDevice, Option<String>)> = entries
        .into_iter()
        .map(|(d, container)| {
            let key = container.or_else(|| parse_bt_mac(&d.id).map(|m| format!("mac:{m:012X}")));
            (d, key)
        })
        .collect();
    ranked.sort_by(|(a, _), (b, _)| {
        b.connected
            .cmp(&a.connected)
            .then((a.kind == "other").cmp(&(b.kind == "other")))
            .then(is_classic(&b.id).cmp(&is_classic(&a.id)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let mut kept: Vec<(BtDevice, Option<String>)> = Vec::with_capacity(ranked.len());
    for (dev, key) in ranked {
        let duplicate = kept.iter().any(|(existing, existing_key)| match (&key, existing_key) {
            (Some(k1), Some(k2)) => k1 == k2,
            _ => existing.name.eq_ignore_ascii_case(&dev.name),
        });
        if !duplicate {
            kept.push((dev, key));
        }
    }
    let mut out: Vec<BtDevice> = kept.into_iter().map(|(d, _)| d).collect();
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

/// Deduplicate dual-mode Classic + LE devices (keeps MAC-distinct identically named devices separate).
pub fn tidy(out: Vec<BtDevice>) -> Vec<BtDevice> {
    tidy_entries(out.into_iter().map(|d| (d, None)).collect())
}

fn with_com<T>(f: impl FnOnce() -> windows::core::Result<T>) -> Result<T, String> {
    let _com = super::ComApartment::mta();
    f().map_err(|e| e.message().to_string())
}

/// Extract a 48-bit Bluetooth MAC from a Classic device ID (`BTHENUM\DEV_<12HEX>…`) or AEP ID.
pub fn parse_bt_mac(id: &str) -> Option<u64> {
    let upper = id.to_ascii_uppercase();
    if let Some(pos) = upper.find("DEV_") {
        let hex: String = upper[pos + 4..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() == 12 {
            return u64::from_str_radix(&hex, 16).ok();
        }
    }
    // Also match `xx:xx:xx:xx:xx:xx` at the end of AEP IDs (`Bluetooth#Bluetooth...-<mac>`).
    if let Some(tail) = upper.rsplit('-').next() {
        let hex: String = tail.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() == 12 {
            return u64::from_str_radix(&hex, 16).ok();
        }
    }
    None
}

fn format_guid_braced(g: GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1, g.data2, g.data3, g.data4[0], g.data4[1], g.data4[2], g.data4[3], g.data4[4], g.data4[5], g.data4[6], g.data4[7]
    )
}

fn container_id_of(id: &str) -> Option<GUID> {
    let found = DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::from(PAIRED_AQS),
        &keys(&[NODE_CONTAINER]),
        DeviceInformationKind::Device,
    )
    .ok()?
    .join()
    .ok()?;
    for info in found {
        if info.Id().ok().is_some_and(|cur| cur.to_string().eq_ignore_ascii_case(id)) {
            let map = info.Properties().ok()?;
            return prop::<GUID>(&map, NODE_CONTAINER);
        }
    }
    None
}

/// Paired devices, from their device nodes (milliseconds, radio on or off).
pub fn devices() -> Result<Vec<BtDevice>, String> {
    with_com(|| {
        let found = DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
            &HSTRING::from(PAIRED_AQS),
            &keys(&[NODE_CONNECTED, NODE_COD, NODE_CONTAINER]),
            DeviceInformationKind::Device,
        )?
        .join()?;
        let mut out = Vec::new();
        for info in found {
            let name = info.Name()?.to_string();
            if name.is_empty() {
                continue;
            }
            let map = info.Properties()?;
            let connected = prop::<bool>(&map, NODE_CONNECTED).unwrap_or(false);
            let major = prop::<u32>(&map, NODE_COD).map(|cod| ((cod >> 8) & 0x1f) as u16);
            let container = prop::<GUID>(&map, NODE_CONTAINER).map(|g| format!("cid:{}", format_guid_braced(g)));
            out.push((
                BtDevice { id: info.Id()?.to_string(), kind: kind_of(major, None, &name), name, connected, paired: true },
                container,
            ));
        }
        Ok(tidy_entries(out))
    })
}

/// Connect or disconnect a paired Bluetooth audio device via Windows Core Audio `KSPROPSETID_BtAudio`
/// (`KSPROPERTY_ONESHOT_RECONNECT` / `KSPROPERTY_ONESHOT_DISCONNECT`), matching by `PKEY_Device_ContainerId`.
fn toggle_bt_audio(container: GUID, connect: bool) -> Result<bool, String> {
    let target = format_guid_braced(container).to_ascii_lowercase();
    let prop_id = if connect { KSPROPERTY_ONESHOT_RECONNECT } else { KSPROPERTY_ONESHOT_DISCONNECT };
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message().to_string())?;
        let collection = enumerator
            .EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))
            .map_err(|e| e.message().to_string())?;
        let count = collection.GetCount().unwrap_or(0);
        let mut matched = false;
        let mut succeeded = false;
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else { continue };
            let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { continue };
            let Ok(pv) = store.GetValue(&PKEY_DEVICE_CONTAINER_ID) else { continue };
            let Ok(pw) = PropVariantToStringAlloc(&pv) else { continue };
            let cid = pw.to_string().unwrap_or_default().to_ascii_lowercase();
            CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
            if cid != target {
                continue;
            }
            matched = true;
            let Ok(topo) = dev.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else { continue };
            let Ok(conn) = topo.GetConnector(0) else { continue };
            let Ok(remote) = conn.GetConnectedTo() else { continue };
            let Ok(part) = remote.cast::<IPart>() else { continue };
            let Ok(remote_topo) = part.GetTopologyObject() else { continue };
            let Ok(remote_id) = remote_topo.GetDeviceId() else { continue };
            let remote_dev = enumerator.GetDevice(PCWSTR(remote_id.0));
            CoTaskMemFree(Some(remote_id.0 as *const core::ffi::c_void));
            let Ok(remote_dev) = remote_dev else { continue };
            let Ok(ks) = remote_dev.Activate::<IKsControl>(CLSCTX_ALL, None) else { continue };
            let ks_prop = KSIDENTIFIER {
                Anonymous: KSIDENTIFIER_0 {
                    Anonymous: KSIDENTIFIER_0_0 {
                        Set: KSPROPSETID_BTAUDIO,
                        Id: prop_id,
                        Flags: KSPROPERTY_TYPE_GET,
                    },
                },
            };
            let mut returned = 0u32;
            if ks
                .KsProperty(
                    &ks_prop,
                    std::mem::size_of::<KSIDENTIFIER>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                )
                .is_ok()
            {
                succeeded = true;
            }
        }
        Ok(matched && succeeded)
    }
}

/// Classic Bluetooth connect fallback: re-enable installed Classic services (`BLUETOOTH_SERVICE_ENABLE`).
/// Never calls `BLUETOOTH_SERVICE_DISABLE` on disconnect: disabling services unloads their PnP drivers
/// and strands non-audio peripherals (mice, keyboards, controllers) unconnectable afterwards.
fn enable_bt_classic_services(mac: u64) -> Result<(), String> {
    let mut info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        Address: BLUETOOTH_ADDRESS { Anonymous: BLUETOOTH_ADDRESS_0 { ullLong: mac } },
        ..Default::default()
    };
    let mut count = 0u32;
    let _ = unsafe { BluetoothEnumerateInstalledServices(None, &info, &mut count, None) };
    if count == 0 {
        return Err("no connectable Bluetooth services found".into());
    }
    let mut guids = vec![GUID::default(); count as usize];
    let code = unsafe { BluetoothEnumerateInstalledServices(None, &info, &mut count, Some(guids.as_mut_ptr())) };
    if code != 0 {
        return Err(format!("could not enumerate Bluetooth services ({code})"));
    }
    guids.truncate(count as usize);
    let mut any_ok = false;
    for guid in &guids {
        if unsafe { BluetoothSetServiceState(None, &mut info, guid, BLUETOOTH_SERVICE_ENABLE) } == 0 {
            any_ok = true;
        }
    }
    if any_ok {
        Ok(())
    } else {
        Err("Windows refused the Bluetooth state change (make sure the device is powered on)".into())
    }
}

/// Connect or disconnect a paired Bluetooth device directly inside Lucent.
pub fn connect(id: &str, want_connect: bool) -> Result<(), String> {
    with_com(|| {
        if let Some(container) = container_id_of(id) {
            if let Ok(true) = toggle_bt_audio(container, want_connect) {
                return Ok(());
            }
        }
        if want_connect {
            if let Some(mac) = parse_bt_mac(id) {
                enable_bt_classic_services(mac)
                    .map_err(|msg| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, msg))?;
                return Ok(());
            }
        } else {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Non-audio Bluetooth peripherals disconnect when powered off (or use Forget to unpair)",
            ));
        }
        Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "Couldn't connect this Bluetooth device directly (make sure it is awake and in range)",
        ))
    })
}

/// Remove / unpair a paired Bluetooth device directly inside Lucent (works for both Classic and LE).
pub fn unpair(id: &str) -> Result<(), String> {
    with_com(|| {
        if let Some(container) = container_id_of(id) {
            let cid = format_guid_braced(container);
            let aqs = format!(
                "System.Devices.ContainerId:=\"{cid}\" AND System.Devices.Aep.IsPaired:=System.StructuredQueryType.Boolean#True"
            );
            if let Ok(found) = DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
                &HSTRING::from(aqs),
                &keys(&[]),
                DeviceInformationKind::AssociationEndpoint,
            )
            .and_then(|op| op.join())
            {
                let mut unpaired = false;
                for info in found {
                    if let Ok(pairing) = info.Pairing() {
                        if let Ok(res) = pairing.UnpairAsync().and_then(|op| op.join()) {
                            if matches!(
                                res.Status(),
                                Ok(DeviceUnpairingResultStatus::Unpaired | DeviceUnpairingResultStatus::AlreadyUnpaired)
                            ) {
                                unpaired = true;
                            }
                        }
                    }
                }
                if unpaired {
                    return Ok(());
                }
            }
        }
        if let Some(mac) = parse_bt_mac(id) {
            let addr = BLUETOOTH_ADDRESS { Anonymous: BLUETOOTH_ADDRESS_0 { ullLong: mac } };
            let code = unsafe { BluetoothRemoveDevice(&addr) };
            if code == 0 {
                return Ok(());
            }
        }
        Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "Could not remove this Bluetooth device"))
    })
}

/// How long a nearby scan listens at most.
const NEARBY_SCAN: Duration = Duration::from_secs(6);

/// Unpaired devices seen nearby within `NEARBY_SCAN` (sooner if Windows ends its enumeration first).
pub fn nearby() -> Result<Vec<BtDevice>, String> {
    use std::sync::{Arc, Mutex as StdMutex};
    use windows::Devices::Enumeration::DeviceWatcher;
    with_com(|| {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let watcher = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
            &HSTRING::from(NEARBY_AQS),
            &keys(&[COD_MAJOR, LE_CATEGORY]),
            DeviceInformationKind::AssociationEndpoint,
        )?;
        let sink = seen.clone();
        let added_tok = watcher.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(move |_, info| {
            let Some(info) = info.as_ref() else { return Ok(()) };
            let name = info.Name()?.to_string();
            if !name.is_empty() {
                let map = info.Properties()?;
                let kind = kind_of(prop::<u16>(&map, COD_MAJOR), prop::<u16>(&map, LE_CATEGORY), &name);
                sink.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(BtDevice { id: info.Id()?.to_string(), name, kind, connected: false, paired: false });
            }
            Ok(())
        }))?;
        let (done, wait) = mpsc::channel();
        let done_tok = watcher.EnumerationCompleted(&TypedEventHandler::<DeviceWatcher, IInspectable>::new(move |_, _| {
            let _ = done.send(());
            Ok(())
        }))?;
        watcher.Start()?;
        let _ = wait.recv_timeout(NEARBY_SCAN);
        let _ = watcher.Stop();
        let _ = watcher.RemoveAdded(added_tok);
        let _ = watcher.RemoveEnumerationCompleted(done_tok);
        let out = std::mem::take(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(tidy(out))
    })
}

/// Submit the user's inline response (or cancellation) to an active Bluetooth PIN / confirmation prompt.
pub fn pair_respond(accept: bool, pin: Option<String>) {
    let mut state = PAIR_STATE.lock();
    if let Some(active) = state.as_mut() {
        if !accept {
            active.cancelled = true;
            if let Some(tx) = active.reply.take() {
                let _ = tx.send((false, None));
            }
            if let Some(cancel) = active.cancel.take() {
                drop(state);
                cancel();
            }
        } else if let Some(tx) = active.reply.take() {
            let _ = tx.send((true, pin));
        }
    }
}

/// Pairs a nearby device with full inline custom pairing (ConfirmOnly, ConfirmPinMatch, ProvidePin, DisplayPin).
/// Never forces the user out to Windows Settings.
pub fn pair(app: &AppHandle, id: &str) -> Result<(), String> {
    use DevicePairingResultStatus as S;
    let pair_gen = PAIR_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    // Cancel any leftover attempt from an earlier call without letting it clobber our generation later.
    if let Some(mut prev) = PAIR_STATE.lock().replace(ActivePair { pair_gen, reply: None, cancel: None, cancelled: false }) {
        if let Some(tx) = prev.reply.take() {
            let _ = tx.send((false, None));
        }
        if let Some(cancel) = prev.cancel.take() {
            cancel();
        }
    }

    let status = with_com(|| {
        let info = DeviceInformation::CreateFromIdAsync(&HSTRING::from(id))?.join()?;
        let name = info.Name().map(|n| n.to_string()).unwrap_or_default();
        let custom = info.Pairing()?.Custom()?;
        let app_clone = app.clone();
        let token = custom.PairingRequested(&TypedEventHandler::<_, DevicePairingRequestedEventArgs>::new(move |_, args| {
            let Some(args) = args.as_ref() else { return Ok(()) };
            // If this attempt was superseded or cancelled before Windows fired PairingRequested, reject immediately.
            let stale_or_cancelled = {
                let guard = PAIR_STATE.lock();
                !guard.as_ref().is_some_and(|a| a.pair_gen == pair_gen && !a.cancelled)
            };
            if stale_or_cancelled {
                return Ok(());
            }
            let kind = args.PairingKind()?;
            if kind == DevicePairingKinds::ConfirmOnly {
                let _ = args.Accept();
            } else if kind == DevicePairingKinds::DisplayPin {
                // DisplayPin (Bluetooth keyboards): show the PIN in our UI and accept immediately
                // WITHOUT holding a deferral (holding a deferral stalls the pairing handshake for 45 s!).
                // Clicking Cancel in the UI cancels the `PairAsync` operation directly.
                let pin = args.Pin().ok().map(|p| p.to_string());
                let _ = app_clone.emit(
                    "bt:pair-prompt",
                    PairPromptPayload { kind: "displayPin", name: name.clone(), pin },
                );
                let _ = args.Accept();
            } else if kind == DevicePairingKinds::ConfirmPinMatch || kind == DevicePairingKinds::ProvidePin {
                let deferral = args.GetDeferral()?;
                let pin = if kind == DevicePairingKinds::ProvidePin { None } else { args.Pin().ok().map(|p| p.to_string()) };
                let (tx, rx) = mpsc::channel();
                {
                    let mut guard = PAIR_STATE.lock();
                    let Some(active) = guard.as_mut().filter(|a| a.pair_gen == pair_gen && !a.cancelled) else {
                        let _ = deferral.Complete();
                        return Ok(());
                    };
                    active.reply = Some(tx);
                }
                let _ = app_clone.emit(
                    "bt:pair-prompt",
                    PairPromptPayload {
                        kind: if kind == DevicePairingKinds::ConfirmPinMatch { "confirmPin" } else { "providePin" },
                        name: name.clone(),
                        pin,
                    },
                );
                let args_owned = args.clone();
                let is_provide = kind == DevicePairingKinds::ProvidePin;
                let _ = std::thread::Builder::new().name("lucent-bt-pair-wait".into()).spawn(move || {
                    let _com = super::ComApartment::mta();
                    if let Ok((true, entered)) = rx.recv_timeout(Duration::from_secs(45)) {
                        if is_provide {
                            if let Some(p) = entered.filter(|s| !s.is_empty()) {
                                let _ = args_owned.AcceptWithPin(&HSTRING::from(p));
                            }
                        } else {
                            let _ = args_owned.Accept();
                        }
                    }
                    let _ = deferral.Complete();
                });
            }
            Ok(())
        }))?;
        let kinds = DevicePairingKinds::ConfirmOnly
            | DevicePairingKinds::DisplayPin
            | DevicePairingKinds::ProvidePin
            | DevicePairingKinds::ConfirmPinMatch;
        let op = custom.PairAsync(kinds)?;
        let op_cancel = op.clone();
        let already_cancelled = {
            let mut guard = PAIR_STATE.lock();
            if let Some(active) = guard.as_mut().filter(|a| a.pair_gen == pair_gen) {
                if active.cancelled {
                    true
                } else {
                    active.cancel = Some(Box::new(move || {
                        let _ = op_cancel.Cancel();
                    }));
                    false
                }
            } else {
                true
            }
        };
        if already_cancelled {
            let _ = op.Cancel();
        }
        let res = op.join();
        let _ = custom.RemovePairingRequested(token);
        {
            let mut guard = PAIR_STATE.lock();
            if guard.as_ref().is_some_and(|a| a.pair_gen == pair_gen) {
                *guard = None;
            }
        }
        Ok(res?.Status()?)
    })?;

    match status {
        S::Paired | S::AlreadyPaired => Ok(()),
        S::RejectedByHandler | S::PairingCanceled => Err("Pairing cancelled".into()),
        S::AuthenticationFailure => Err("Incorrect PIN or authentication rejected".into()),
        S::AuthenticationTimeout => Err("Pairing timed out — make sure the device is in pairing mode".into()),
        other => Err(format!("Pairing failed ({})", other.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_classes_map_to_icons() {
        assert_eq!(kind_of(Some(4), None, "WH-1000XM4"), "audio");
        assert_eq!(kind_of(Some(5), None, "MX Keys"), "keyboard");
        assert_eq!(kind_of(Some(5), None, "MX Master 3"), "mouse");
        assert_eq!(kind_of(Some(5), None, "Xbox Wireless Controller"), "controller");
        assert_eq!(kind_of(Some(2), None, "Pixel 8"), "phone");
        assert_eq!(kind_of(None, Some(15), "Logi POP Keys"), "keyboard");
        assert_eq!(kind_of(None, Some(15), "Pebble M350"), "mouse");
        assert_eq!(kind_of(None, None, "Galaxy Buds2"), "audio");
        assert_eq!(kind_of(None, None, "Thermostat"), "other");
    }

    #[test]
    fn tidy_deduplicates_non_adjacent_dual_mode_devices() {
        let out = tidy(vec![
            BtDevice { id: "c1".into(), name: "WH-1000XM4".into(), kind: "audio", connected: true, paired: true },
            BtDevice { id: "m1".into(), name: "MX Master 3".into(), kind: "mouse", connected: true, paired: true },
            BtDevice { id: "l1".into(), name: "wh-1000xm4".into(), kind: "other", connected: false, paired: true },
            BtDevice { id: "k1".into(), name: "AirPods".into(), kind: "audio", connected: false, paired: true },
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].name, "MX Master 3");
        assert_eq!(out[1].name, "WH-1000XM4");
        assert!(out[1].connected);
        assert_eq!(out[1].kind, "audio");
        assert_eq!(out[2].name, "AirPods");

        // Disconnected dual-mode headset: Classic BTHENUM wins over BTHLE so audio/MAC connect still works.
        let tied = tidy(vec![
            BtDevice { id: r"BTHLE\DEV_AABBCCDDEEFF\8&1".into(), name: "AirPods Pro".into(), kind: "audio", connected: false, paired: true },
            BtDevice { id: r"BTHENUM\DEV_AABBCCDDEEFF\8&2".into(), name: "AirPods Pro".into(), kind: "audio", connected: false, paired: true },
        ]);
        assert_eq!(tied.len(), 1);
        assert!(tied[0].id.starts_with("BTHENUM\\"));

        // Two distinct identically named controllers with different ContainerIds/MACs must BOTH remain visible.
        let two_pads = tidy_entries(vec![
            (BtDevice { id: r"BTHENUM\DEV_111111111111\8&1".into(), name: "Xbox Wireless Controller".into(), kind: "controller", connected: true, paired: true }, Some("cid:{1111}".into())),
            (BtDevice { id: r"BTHENUM\DEV_222222222222\8&2".into(), name: "Xbox Wireless Controller".into(), kind: "controller", connected: false, paired: true }, Some("cid:{2222}".into())),
        ]);
        assert_eq!(two_pads.len(), 2);
    }

    #[test]
    fn parses_classic_and_aep_mac_addresses() {
        assert_eq!(parse_bt_mac(r"BTHENUM\DEV_AABBCCDDEEFF\8&1234&0&BLUETOOTHDEVICE_AABBCCDDEEFF"), Some(0xAABBCCDDEEFF));
        assert_eq!(parse_bt_mac("Bluetooth#Bluetooth11:22:33:44:55:66-aa:bb:cc:dd:ee:ff"), Some(0xAABBCCDDEEFF));
        assert_eq!(parse_bt_mac("USB\\VID_046D"), None);
    }

    /// Live: the nearby scan ends on its own (it used to hang) and lists only unpaired devices.
    #[test]
    #[ignore]
    fn nearby_scan_returns_in_time() {
        let t = std::time::Instant::now();
        let found = super::nearby().expect("scan");
        assert!(t.elapsed() < super::NEARBY_SCAN + Duration::from_secs(3));
        assert!(found.iter().all(|d| !d.paired));
        println!("{} nearby in {:?}: {:?}", found.len(), t.elapsed(), found.iter().map(|d| &d.name).collect::<Vec<_>>());
        let t = std::time::Instant::now();
        let paired = super::devices().expect("paired");
        println!("{} paired in {:?}", paired.len(), t.elapsed());
        assert!(paired.iter().all(|d| d.paired) && t.elapsed() < Duration::from_secs(2));
    }
}
