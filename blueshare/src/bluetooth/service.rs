// A single HID over GATT service carrying both the keyboard(Report ID 1) and the mouse(Report ID 2).
//
// Bluekey used to register the keyboard and the mouse as two separate HID services. Linux and Windows
// hosts bind every HID service a device has, but Android's HID host only binds the *first* HID service
// it discovers on a device and ignores the rest, so Android phones ended up with only the mouse(or only
// the keyboard). A composite service with one Report Map and one Report characteristic per report,
// like real keyboard + touchpad combos use, works everywhere.
use std::{
    collections::{HashMap, HashSet},
    sync::{OnceLock, Weak},
    time::Duration
};

use bluer::{
    Adapter, AdapterEvent, AdapterProperty, Address, DeviceEvent, DeviceProperty,
    adv::{Advertisement, AdvertisementHandle},
    gatt::local::{Application, ApplicationHandle, ReqError, Service}
};
use futures::{StreamExt, stream::{self, BoxStream, SelectAll}};
use log::{debug, info, warn};
use tokio::{
    sync::{RwLock, broadcast, mpsc},
    time::{Instant, MissedTickBehavior}
};

use super::{
    DeviceMap,
    hid::{self, Protocol, characteristics::callback},
    keyboard::{self, Keyboard, KeyboardGatt, KeyboardReturnEvent, KeyboardState},
    mouse::{self, Mouse, MouseGatt, MouseReturnEvent, MouseServer}
};

// GAP appearance: Keyboard
const APPEARANCE: u16 = 0x03C1;
// How often the advertisement is registered again while no host is subscribed to input(see keep_advertising)
const IDLE_READVERTISE: Duration = Duration::from_secs(60);
// How long after a bonded device connects(or a host first uses the service) it's checked for a subscription(see
// keep_serving). The host has to be done setting up its reconnection by then: registering the service again 6
// seconds after a Galaxy S22+ reconnected made it drop the link(connection timeout) every time, while doing it on a
// connection that had been up for minutes worked.
const SUBSCRIBE_GRACE: Duration = Duration::from_secs(30);
// How long the HID service stays unregistered when it's registered again. Restarting bluekeyd, which made the phone
// subscribe again, leaves it unregistered for about this long.
const REREGISTER_GAP: Duration = Duration::from_millis(500);
// The service is registered again for the same device at most this often, so a host that reacts badly to it isn't
// put through it over and over
const REREGISTER_PER_DEVICE: Duration = Duration::from_secs(10 * 60);

// Keeps the HID service and its advertisement registered for as long as it's alive
pub struct HidService {
    advertiser: tokio::task::JoinHandle<()>,
    server: tokio::task::JoinHandle<()>
}
impl Drop for HidService {
    fn drop(&mut self) {
        self.advertiser.abort();
        self.server.abort();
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

async fn advertise_again(adapter: &Adapter, name: &str) -> Option<AdvertisementHandle> {
    for attempt in 1..=5 {
        match adapter.advertise(advertisement(name.to_string())).await {
            Ok(handle) => return Some(handle),
            Err(error) => {
                warn!("Advertising again failed(attempt {}/5): {}", attempt, error);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    None
}

// Powering the adapter off(btmgmt/bluetoothctl power off, toggling BR/EDR, suspending the laptop) makes the
// kernel drop every advertising instance, and BlueZ doesn't put registered advertisements back on power on.
// Without one, a bonded phone has nothing to reconnect to, so register it again every time the adapter powers on.
//
// An advertisement can also be registered and still not reach the phone: BlueZ's ActiveInstances only counts
// registrations, and after a reboot a phone has been seen not to find the PC until the advertisement was registered
// again, with no error anywhere. So while no host is subscribed to input, which is when one may be looking for the
// PC, it's also registered again every minute.
async fn keep_advertising(adapter: Adapter, name: String, first: AdvertisementHandle, mut events: BoxStream<'static, AdapterEvent>, gatt: HidGatt) {
    let mut current = Some(first);
    let mut idle = tokio::time::interval_at(Instant::now() + IDLE_READVERTISE, IDLE_READVERTISE);
    idle.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(true))) => {
                    // The old registration's kernel instance is already gone, drop it before registering a new one
                    drop(current.take());
                    current = advertise_again(&adapter, &name).await;
                    if current.is_some() {
                        info!("Bluetooth adapter powered on, advertising again so the phone can reconnect");
                    }
                },
                Some(_) => {},
                None => return
            },
            _ = idle.tick() => {
                if gatt.subscribed() || !adapter.is_powered().await.unwrap_or(false) {
                    continue
                }
                // The new one is registered before the old one is dropped, so the PC never stops advertising
                if let Some(handle) = advertise_again(&adapter, &name).await {
                    debug!("No host is subscribed to input, advertising registered again");
                    current = Some(handle);
                }
            }
        }
    }
}

// The keyboard and mouse report descriptors, each with its own Report ID, back to back in one Report Map
fn report_map() -> &'static [u8] {
    static REPORT_MAP: OnceLock<Vec<u8>> = OnceLock::new();
    REPORT_MAP.get_or_init(|| [keyboard::data::REPORT_DESCRIPTOR, mouse::data::REPORT_DESCRIPTOR].concat())
}

// Everything the HID service is made of. BlueZ keeps the characteristics it's given, so registering the service
// again(see keep_serving) takes new ones, made from this.
#[derive(Clone)]
struct HidGatt {
    keyboard: KeyboardGatt,
    mouse: MouseGatt,
    keyboard_state: Weak<RwLock<DeviceMap<KeyboardState, KeyboardReturnEvent>>>,
    mouse_state: Weak<RwLock<MouseServer>>,
    keyboard_returns: broadcast::Sender<KeyboardReturnEvent>,
    mouse_returns: broadcast::Sender<MouseReturnEvent>
}
impl HidGatt {
    fn new(keyboard: &Keyboard, mouse: &Mouse) -> Self {
        HidGatt {
            keyboard: keyboard.gatt(),
            mouse: mouse.gatt(),
            keyboard_state: keyboard.state.clone(),
            mouse_state: mouse.state.clone(),
            keyboard_returns: keyboard.returns_sender.clone(),
            mouse_returns: mouse.returns_sender.clone()
        }
    }

    // Whether any host is subscribed to keyboard or mouse input
    fn subscribed(&self) -> bool {
        self.keyboard.subscriptions.any() || self.mouse.subscriptions.any()
    }

    fn application(&self) -> Application {
        let keyboard_state = self.keyboard_state.clone();
        let mouse_state = self.mouse_state.clone();
        let keyboard_returns = self.keyboard_returns.clone();
        let mouse_returns = self.mouse_returns.clone();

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
        characteristics.extend(self.keyboard.characteristics());
        characteristics.extend(self.mouse.characteristics());

        Application {
            services: vec![Service {
                uuid: hid::definitions::SERVICE,
                primary: true,
                characteristics,
                ..Default::default()
            }],
            ..Default::default()
        }
    }
}

// Unregisters the HID service and registers it again, which BlueZ tells connected hosts about(Service Changed)
async fn register_again(adapter: &Adapter, gatt: &HidGatt, application: &mut Option<ApplicationHandle>) {
    drop(application.take());
    tokio::time::sleep(REREGISTER_GAP).await;
    let mut attempt: u64 = 0;
    loop {
        attempt += 1;
        match adapter.serve_gatt_application(gatt.application()).await {
            Ok(handle) => {
                *application = Some(handle);
                info!("HID service registered again");
                return
            },
            Err(error) => {
                warn!("Registering the HID service again failed(attempt {}): {}", attempt, error);
                tokio::time::sleep(Duration::from_secs(attempt.min(30))).await;
            }
        }
    }
}

// Devices waiting to be checked for a subscription. Each check gets a number, so one that comes due after the
// device disconnected(or was scheduled again) is ignored.
struct PendingChecks {
    pending: HashMap<Address, u64>,
    next: u64,
    due: mpsc::UnboundedSender<(Address, u64)>
}
impl PendingChecks {
    fn schedule(&mut self, address: Address) {
        self.next += 1;
        self.pending.insert(address, self.next);
        let (due, check) = (self.due.clone(), self.next);
        tokio::spawn(async move {
            tokio::time::sleep(SUBSCRIBE_GRACE).await;
            let _ = due.send((address, check));
        });
    }
    fn disconnected(&mut self, address: Address) {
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

// BlueZ keeps a bonded host's subscriptions to input reports in memory only, so after bluetoothd restarts(a reboot)
// they're gone. The host doesn't know: it reconnects with the service cached, still subscribed as far as it's
// concerned, and every key press and mouse movement goes nowhere, silently. Unregistering the service and
// registering it again while the host is connected makes BlueZ tell it the service changed, and the host sets it
// up again, subscribing in the process(restarting bluekeyd while the phone is connected does the same).
//
// So when no host is subscribed to keyboard or mouse input a few seconds after a bonded device connects, or after a
// host first uses the service, the service is registered again. A device's Connected covers all its links: a phone
// that reconnects its audio over classic Bluetooth first connects over LE without Connected changing, but it uses
// the service(Android writes the keyboard LEDs) once its LE link is up. If the device isn't a HID host(headphones, say),
// registering again changes nothing. A host with a stale setup can't be told apart while another host is subscribed:
// BlueZ doesn't say which host a subscription belongs to.
async fn keep_serving(adapter: Adapter, gatt: HidGatt, first: ApplicationHandle) {
    let mut application = Some(first);
    // Register(address): a host used the service for the first time since bluekeyd started(or a bridge targeted it)
    let mut keyboard_returns = gatt.keyboard_returns.subscribe();
    let mut mouse_returns = gatt.mouse_returns.subscribe();

    // Watched before listing the known devices, so none that appears in between is missed
    let mut adapter_events = match adapter.events().await {
        Ok(events) => events.boxed(),
        Err(error) => {
            warn!("Can't watch Bluetooth devices({}), a host that reconnects without subscribing to input won't be noticed", error);
            // Keep the service registered
            return std::future::pending().await
        }
    };

    let (due, mut checks) = mpsc::unbounded_channel();
    let mut pending = PendingChecks { pending: HashMap::new(), next: 0, due };
    let mut watched = HashSet::new();
    let mut device_events = SelectAll::new();
    // When the service was last registered again because of each device
    let mut registered_again: HashMap<Address, Instant> = HashMap::new();

    for address in adapter.device_addresses().await.unwrap_or_default() {
        if let Some(events) = watch_device(&adapter, address).await {
            watched.insert(address);
            device_events.push(events);
        }
        // Already connected when bluekeyd started
        let connected = match adapter.device(address) {
            Ok(device) => device.is_connected().await.unwrap_or(false),
            Err(_) => false
        };
        if connected && is_paired(&adapter, address).await {
            pending.schedule(address);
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
                    pending.disconnected(address);
                },
                Some(_) => {},
                // bluetoothd is gone, and bluekeyd with it. Keep the service registered until then.
                None => return std::future::pending().await
            },
            Some((address, event)) = device_events.next() => match event {
                // Only bonded devices: a host pairing for the first time subscribes by itself
                DeviceEvent::PropertyChanged(DeviceProperty::Connected(true)) => {
                    if is_paired(&adapter, address).await {
                        info!("{} connected", address);
                        pending.schedule(address);
                    }
                },
                DeviceEvent::PropertyChanged(DeviceProperty::Connected(false)) => {
                    if pending.pending.contains_key(&address) || registered_again.contains_key(&address) {
                        info!("{} disconnected", address);
                    }
                    pending.disconnected(address);
                },
                _ => {}
            },
            // Never closed, `gatt` holds the senders
            event = keyboard_returns.recv() => if let Ok(KeyboardReturnEvent::Register(address)) = event {
                pending.schedule(address);
            },
            event = mouse_returns.recv() => if let Ok(MouseReturnEvent::Register(address)) = event {
                pending.schedule(address);
            },
            Some((address, check)) = checks.recv() => {
                if !pending.take(address, check) || gatt.subscribed() {
                    continue
                }
                if let Some(last) = registered_again.get(&address) && last.elapsed() < REREGISTER_PER_DEVICE {
                    warn!(
                        "Still no host subscribed to keyboard or mouse input since {} connected, and the HID service was \
                        registered again for it {} seconds ago. If it's a phone, `sudo systemctl restart bluekeyd` while \
                        it's connected, or pair it again", address, last.elapsed().as_secs()
                    );
                    continue
                }
                info!(
                    "No host subscribed to keyboard or mouse input since {} connected or used the HID service. \
                    Registering the service again, so a host that reconnected after BlueZ restarted subscribes again",
                    address
                );
                registered_again.insert(address, Instant::now());
                register_again(&adapter, &gatt, &mut application).await;
            }
        }
    }
}

pub async fn serve(adapter: &Adapter, keyboard: &Keyboard, mouse: &Mouse) -> Result<HidService, bluer::Error> {
    let gatt = HidGatt::new(keyboard, mouse);
    let application = adapter.serve_gatt_application(gatt.application()).await?;

    // Watched before the first advertisement, so a power cycle right after it isn't missed
    let adapter_events = match adapter.events().await {
        Ok(events) => events.boxed(),
        Err(error) => {
            warn!("Can't watch the Bluetooth adapter({}), advertising won't come back after it powers off", error);
            stream::pending().boxed()
        }
    };
    let name = adapter.alias().await.unwrap_or_else(|_| "Bluekey".to_string());
    let first = adapter.advertise(advertisement(name.clone())).await?;
    let advertiser = tokio::spawn(keep_advertising(adapter.clone(), name, first, adapter_events, gatt.clone()));
    let server = tokio::spawn(keep_serving(adapter.clone(), gatt, application));

    info!("Serving combined keyboard + mouse HID service");
    Ok(HidService { advertiser, server })
}
