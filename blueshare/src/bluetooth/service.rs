// A single HID over GATT service carrying both the keyboard(Report ID 1) and the mouse(Report ID 2).
//
// Bluekey used to register the keyboard and the mouse as two separate HID services. Linux and Windows
// hosts bind every HID service a device has, but Android's HID host only binds the *first* HID service
// it discovers on a device and ignores the rest, so Android phones ended up with only the mouse(or only
// the keyboard). A composite service with one Report Map and one Report characteristic per report,
// like real keyboard + touchpad combos use, works everywhere.
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
    time::Duration
};

use bluer::{
    Adapter, AdapterEvent, AdapterProperty, Address, DeviceEvent, DeviceProperty, Uuid,
    adv::{Advertisement, AdvertisementHandle},
    gatt::local::{Application, ApplicationHandle, Characteristic, CharacteristicRead, ReqError, Service}
};
use futures::{StreamExt, pin_mut, stream::{BoxStream, SelectAll}};
use log::{debug, info, warn};
use tokio::sync::{broadcast, mpsc};

use super::{
    hid::{self, Protocol, Subscriptions, characteristics::callback},
    keyboard::{self, Keyboard, KeyboardReturnEvent},
    mouse::{self, Mouse, MouseReturnEvent}
};

// GAP appearance: Keyboard
const APPEARANCE: u16 = 0x03C1;
// How long after a paired device connects(or a host first uses the HID service) it's checked for a subscription to
// input, and how long after the GATT database was changed for it, it's checked again(see keep_subscribed)
const SUBSCRIBE_GRACE: Duration = Duration::from_secs(20);
const RECHECK: Duration = Duration::from_secs(45);
// How many times the GATT database is changed for one connection before giving up(and saying what to do)
const MAX_CHANGES: u32 = 3;

// Keeps the HID service and its advertisement registered for as long as it's alive
pub struct HidService {
    _application: ApplicationHandle,
    advertiser: tokio::task::JoinHandle<()>,
    watcher: tokio::task::JoinHandle<()>
}
impl Drop for HidService {
    fn drop(&mut self) {
        self.advertiser.abort();
        self.watcher.abort();
    }
}

// Advertise with a name: phones(Android in particular) hide nameless LE devices from their Bluetooth scan,
// and pairing from the phone's own scan is what bonds it over LE, the transport HID over GATT uses
fn advertisement(name: String) -> Advertisement {
    Advertisement {
        advertisement_type: bluer::adv::Type::Peripheral,
        service_uuids: [hid::definitions::SERVICE].into(),
        discoverable: Some(true),
        appearance: Some(APPEARANCE),
        local_name: Some(name),

        ..Default::default()
    }
}

// Powering the adapter off(btmgmt/bluetoothctl power off, toggling BR/EDR, suspending the laptop) makes the
// kernel drop every advertising instance, and BlueZ doesn't put registered advertisements back on power on.
// Without one, a bonded phone has nothing to reconnect to, so register it again every time the adapter powers on.
async fn keep_advertising(adapter: Adapter, name: String, first: AdvertisementHandle) {
    let mut current = Some(first);
    let events = match adapter.events().await {
        Ok(events) => events,
        Err(error) => {
            warn!("Can't watch the Bluetooth adapter({}), advertising won't come back after it powers off", error);
            std::future::pending::<()>().await;
            return
        }
    };
    pin_mut!(events);
    while let Some(event) = events.next().await {
        if let AdapterEvent::PropertyChanged(AdapterProperty::Powered(true)) = event {
            // The old registration's kernel instance is already gone, drop it before registering a new one
            current = None;
            for attempt in 1..=5 {
                match adapter.advertise(advertisement(name.clone())).await {
                    Ok(handle) => {
                        info!("Bluetooth adapter powered on, advertising again so the phone can reconnect");
                        current = Some(handle);
                        break
                    },
                    Err(error) => {
                        warn!("Re-advertising after power on failed(attempt {}/5): {}", attempt, error);
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }
    drop(current);
}

// The keyboard and mouse report descriptors, each with its own Report ID, back to back in one Report Map
fn report_map() -> &'static [u8] {
    static REPORT_MAP: OnceLock<Vec<u8>> = OnceLock::new();
    REPORT_MAP.get_or_init(|| [keyboard::data::REPORT_DESCRIPTOR, mouse::data::REPORT_DESCRIPTOR].concat())
}

pub async fn serve(adapter: &Adapter, keyboard: &Keyboard, mouse: &Mouse) -> Result<HidService, bluer::Error> {
    let keyboard_state = keyboard.state.clone();
    let mouse_state = mouse.state.clone();
    let keyboard_returns = keyboard.returns_sender.clone();
    let mouse_returns = mouse.returns_sender.clone();

    // Characteristics that may only exist once per HID service, shared by the keyboard and the mouse
    let mut characteristics = vec![
        hid::characteristics::protocol_mode(
            callback!(|request| keyboard_state {
                debug!("Read protocol by {}", request.device_address);
                let protocol = match keyboard_state.upgrade() {
                    Some(state) => {
                        let state = state.read().await;
                        state.get_device(request.device_address).map(|device| device.protocol)
                    },
                    None => None
                };
                Ok(vec![protocol.unwrap_or(Protocol::Report).into()])
            }),
            callback!(|value, request| keyboard_state, mouse_state {
                info!("{} set the protocol mode to {:?}", request.device_address, value);
                let protocol = match value.first() {
                    Some(0) => Protocol::Boot,
                    Some(1) => Protocol::Report,
                    _ => return Ok(())
                };
                // Protocol mode applies to the whole service, so to both the keyboard and the mouse
                if let Some(state) = keyboard_state.upgrade() {
                    state.write().await.acquire_device(request.device_address).await.protocol = protocol;
                }
                if let Some(state) = mouse_state.upgrade() {
                    state.write().await.acquire_device(request.device_address).await.protocol = protocol;
                }
                Ok(())
            })
        ),
        hid::characteristics::information(hid::HID_INFORMATION),
        hid::characteristics::control_point(callback!(|value, request| keyboard_returns, mouse_returns {
            debug!("Write control point by {} with {:?}", request.device_address, value);
            let address = request.device_address;
            let (keyboard_event, mouse_event) = match value.first() {
                Some(0) => (KeyboardReturnEvent::Suspend(address), MouseReturnEvent::Suspend(address)),
                Some(1) => (KeyboardReturnEvent::Wake(address), MouseReturnEvent::Wake(address)),
                _ => return Err(ReqError::Failed)
            };
            let _ = keyboard_returns.send(keyboard_event);
            let _ = mouse_returns.send(mouse_event);
            Ok(())
        })),
        // A host reading the report map is setting this up as its keyboard and mouse, so register it with both(this
        // is what makes it show up as "Keyboard, Mouse" in `bluekey list`, notification sessions carry no address)
        hid::characteristics::report_map(callback!(|request| keyboard_state, mouse_state {
            info!("{} read the report map(setting up the keyboard and mouse)", request.device_address);
            if let Some(state) = keyboard_state.upgrade() {
                state.write().await.acquire_device(request.device_address).await;
            }
            if let Some(state) = mouse_state.upgrade() {
                state.write().await.acquire_device(request.device_address).await;
            }
            Ok(report_map().to_vec())
        })),
    ];
    characteristics.extend(keyboard.take_characteristics());
    characteristics.extend(mouse.take_characteristics());

    let application = adapter.serve_gatt_application(Application {
        services: vec![Service {
            uuid: hid::definitions::SERVICE,
            primary: true,
            characteristics,
            ..Default::default()
        }],
        ..Default::default()
    }).await?;

    let name = adapter.alias().await.unwrap_or_else(|_| "Bluekey".to_string());
    let first = adapter.advertise(advertisement(name.clone())).await?;
    let advertiser = tokio::spawn(keep_advertising(adapter.clone(), name, first));
    let watcher = tokio::spawn(keep_subscribed(
        adapter.clone(),
        keyboard.subscriptions.clone(),
        mouse.subscriptions.clone(),
        keyboard.returns_sender.subscribe(),
        mouse.returns_sender.subscribe()
    ));

    info!("Serving combined keyboard + mouse HID service");
    Ok(HidService { _application: application, advertiser, watcher })
}

// A small GATT service with new random UUIDs. Registering it changes the GATT database, and so its hash, without
// touching the HID service.
fn change_marker() -> Application {
    Application {
        services: vec![Service {
            uuid: Uuid::new_v4(),
            primary: true,
            characteristics: vec![Characteristic {
                uuid: Uuid::new_v4(),
                read: Some(CharacteristicRead {
                    read: true,
                    fun: Box::new(|_| Box::pin(async { Ok(Vec::new()) })),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

// Devices waiting to be checked for a subscription. Each check gets a number, so one that comes due after the device
// disconnected(or was scheduled again) is ignored.
struct PendingChecks {
    pending: HashMap<Address, u64>,
    next: u64,
    due: mpsc::UnboundedSender<(Address, u64)>
}
impl PendingChecks {
    fn schedule(&mut self, address: Address, delay: Duration) {
        self.next += 1;
        self.pending.insert(address, self.next);
        let (due, check) = (self.due.clone(), self.next);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = due.send((address, check));
        });
    }
    fn cancel(&mut self, address: Address) {
        self.pending.remove(&address);
    }
    // Whether a check that came due is still wanted. Each scheduling is checked once.
    fn take(&mut self, address: Address, check: u64) -> bool {
        if self.pending.get(&address) == Some(&check) {
            self.pending.remove(&address);
            true
        } else {
            false
        }
    }
}

async fn watch_device(adapter: &Adapter, address: Address) -> Option<BoxStream<'static, (Address, DeviceEvent)>> {
    let events = adapter.device(address).ok()?.events().await.ok()?;
    Some(events.map(move |event| (address, event)).boxed())
}

async fn is_paired(adapter: &Adapter, address: Address) -> bool {
    match adapter.device(address) {
        Ok(device) => device.is_paired().await.unwrap_or(false),
        Err(_) => false
    }
}

async fn is_connected(adapter: &Adapter, address: Address) -> bool {
    match adapter.device(address) {
        Ok(device) => device.is_connected().await.unwrap_or(false),
        Err(_) => false
    }
}

// BlueZ keeps a bonded host's subscriptions to input reports in memory only(src/gatt-database.c writes just the
// Service Changed one to disk), so after bluetoothd restarts, which includes every reboot, they're gone. A phone that
// reconnects then often doesn't subscribe again: it has the HID service cached, subscribed as far as it knows, and
// everything sent to it goes nowhere, silently. It does set the keyboard up again, subscribing in the process, once
// it sees the GATT database change(Android compares the database hash). After a reboot that only happens sometimes,
// depending on whether the HID service or another one(PipeWire's MIDI, say) got registered first.
//
// So when a paired device is connected and no host is subscribed to keyboard or mouse input, the GATT database is
// changed: a small service with a new random UUID is registered, replacing the previous one. The HID service itself
// is left alone: when it was unregistered and registered again instead, a Galaxy S22+ hung up. If the device isn't a
// HID host(headphones, say), the change means nothing to it. A host with a stale setup can't be told apart while
// another host is subscribed: BlueZ doesn't say which host a subscription belongs to.
async fn keep_subscribed(
    adapter: Adapter,
    keyboard: Subscriptions,
    mouse: Subscriptions,
    mut keyboard_returns: broadcast::Receiver<KeyboardReturnEvent>,
    mut mouse_returns: broadcast::Receiver<MouseReturnEvent>
) {
    let subscribed = || keyboard.any() || mouse.any();
    // The registered change marker, if any
    let mut marker: Option<ApplicationHandle> = None;

    // Watched before listing the known devices, so none that appears in between is missed
    let mut adapter_events = match adapter.events().await {
        Ok(events) => events.boxed(),
        Err(error) => {
            warn!("Can't watch Bluetooth devices({}), a phone that reconnects without subscribing to input won't be noticed", error);
            return
        }
    };

    let (due, mut checks) = mpsc::unbounded_channel();
    let mut pending = PendingChecks { pending: HashMap::new(), next: 0, due };
    // How many times the database was changed for each device's current connection
    let mut changes: HashMap<Address, u32> = HashMap::new();
    let mut watched = HashSet::new();
    let mut device_events = SelectAll::new();

    for address in adapter.device_addresses().await.unwrap_or_default() {
        if let Some(events) = watch_device(&adapter, address).await {
            watched.insert(address);
            device_events.push(events);
        }
        // Already connected when bluekeyd started
        if is_connected(&adapter, address).await && is_paired(&adapter, address).await {
            pending.schedule(address, SUBSCRIBE_GRACE);
        }
    }

    loop {
        tokio::select! {
            event = adapter_events.next() => match event {
                Some(AdapterEvent::DeviceAdded(address)) => {
                    if !watched.contains(&address) {
                        if let Some(events) = watch_device(&adapter, address).await {
                            watched.insert(address);
                            device_events.push(events);
                        }
                    }
                },
                // The device's event stream ends by itself
                Some(AdapterEvent::DeviceRemoved(address)) => {
                    watched.remove(&address);
                    pending.cancel(address);
                    changes.remove(&address);
                },
                Some(_) => {},
                None => return
            },
            Some((address, event)) = device_events.next() => match event {
                // Only bonded devices: a host pairing for the first time subscribes by itself
                DeviceEvent::PropertyChanged(DeviceProperty::Connected(true)) => {
                    if is_paired(&adapter, address).await {
                        changes.remove(&address);
                        pending.schedule(address, SUBSCRIBE_GRACE);
                    }
                },
                DeviceEvent::PropertyChanged(DeviceProperty::Connected(false)) => {
                    pending.cancel(address);
                    changes.remove(&address);
                },
                _ => {}
            },
            // A host used the HID service for the first time since bluekeyd started(or a bridge targeted it). A
            // device's Connected covers all its links, so this is what shows a phone that reconnected its audio over
            // classic Bluetooth first came back over LE.
            event = keyboard_returns.recv() => match event {
                Ok(KeyboardReturnEvent::Register(address)) => pending.schedule(address, SUBSCRIBE_GRACE),
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            },
            event = mouse_returns.recv() => match event {
                Ok(MouseReturnEvent::Register(address)) => pending.schedule(address, SUBSCRIBE_GRACE),
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            },
            Some((address, check)) = checks.recv() => {
                if !pending.take(address, check) || subscribed() || !is_connected(&adapter, address).await {
                    continue
                }
                let count = changes.entry(address).or_insert(0);
                if *count >= MAX_CHANGES {
                    warn!(
                        "{} is connected, but still no host subscribed to keyboard or mouse input. If it's a phone, turn \
                        Input device off and on in its Bluetooth settings for this PC", address
                    );
                    continue
                }
                *count += 1;
                info!(
                    "{} is connected, but no host subscribed to keyboard or mouse input. Changing the GATT database, so a \
                    phone that reconnected after BlueZ restarted sets the keyboard up again(attempt {}/{})",
                    address, count, MAX_CHANGES
                );
                // Replacing the previous marker removes it, which is part of the change
                match adapter.serve_gatt_application(change_marker()).await {
                    Ok(handle) => drop(marker.replace(handle)),
                    Err(error) => warn!("Changing the GATT database failed: {}", error)
                }
                pending.schedule(address, RECHECK);
            }
        }
    }
}
