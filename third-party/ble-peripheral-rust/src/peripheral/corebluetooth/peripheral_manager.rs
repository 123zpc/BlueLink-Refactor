use super::mac_utils;
use super::peripheral_delegate::PeripheralDelegate;
use super::{characteristic_utils::parse_characteristic, mac_extensions::uuid_to_cbuuid};
use crate::error::{Error, ErrorType};
use crate::gatt::peripheral_event::PeripheralEvent;
use crate::gatt::service::Service;
use objc2::msg_send_id;
use objc2::{rc::Retained, runtime::AnyObject, ClassType};
use objc2_core_bluetooth::{
    CBAdvertisementDataLocalNameKey, CBAdvertisementDataServiceUUIDsKey, CBCharacteristic,
    CBManager, CBManagerAuthorization, CBManagerState, CBMutableCharacteristic, CBMutableService,
    CBPeripheralManager,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use std::collections::HashMap;
use std::ffi::CString;
use std::thread;
use tokio::runtime;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::oneshot;
use uuid::Uuid;

pub(crate) enum ManagerEvent {
    IsPowered {
        responder: oneshot::Sender<Result<bool, Error>>,
    },
    IsAdvertising {
        responder: oneshot::Sender<Result<bool, Error>>,
    },
    StartAdvertising {
        name: String,
        uuids: Vec<Uuid>,
        responder: oneshot::Sender<Result<(), Error>>,
    },
    StopAdvertising {
        responder: oneshot::Sender<Result<(), Error>>,
    },
    AddService {
        service: Service,
        responder: oneshot::Sender<Result<(), Error>>,
    },
    UpdateCharacteristic {
        characteristic: Uuid,
        value: Vec<u8>,
        responder: oneshot::Sender<Result<(), Error>>,
    },
}

// Handle Peripheral Manager and all communication in a dedicated thread that exits cleanly
// once the owning Peripheral drops its command sender (avoiding busy-spin and OnceCell lock-in).
pub fn run_peripheral_thread(sender: Sender<PeripheralEvent>, listener: Receiver<ManagerEvent>) {
    thread::spawn(move || {
        let Ok(runtime) = runtime::Builder::new_current_thread().enable_time().build() else {
            log::error!("Failed to create runtime");
            return;
        };
        runtime.block_on(async move {
            let mut peripheral_manager = PeripheralManager::new(sender, listener);
            while peripheral_manager.handle_event().await {}
            peripheral_manager.stop_advertising();
        });
    });
}

#[derive(Debug)]
struct PeripheralManager {
    manager_event: Receiver<ManagerEvent>,
    cb_peripheral_manager: Retained<CBPeripheralManager>,
    peripheral_delegate: Retained<PeripheralDelegate>,
    cached_characteristics: HashMap<Uuid, Retained<CBMutableCharacteristic>>,
}

impl PeripheralManager {
    fn new(sender_tx: mpsc::Sender<PeripheralEvent>, listener: Receiver<ManagerEvent>) -> Self {
        let delegate: Retained<PeripheralDelegate> = PeripheralDelegate::new(sender_tx);
        let label: CString = CString::new("CBqueue").unwrap();
        let queue: *mut std::ffi::c_void = unsafe {
            mac_utils::dispatch_queue_create(label.as_ptr(), mac_utils::DISPATCH_QUEUE_SERIAL)
        };
        let queue: *mut AnyObject = queue.cast();
        let peripheral_manager: Retained<CBPeripheralManager> = unsafe {
            msg_send_id![CBPeripheralManager::alloc(), initWithDelegate: &**delegate, queue: queue]
        };

        Self {
            manager_event: listener,
            cb_peripheral_manager: peripheral_manager,
            peripheral_delegate: delegate,
            cached_characteristics: HashMap::new(),
        }
    }

    async fn handle_event(&mut self) -> bool {
        let Some(event) = self.manager_event.recv().await else {
            return false;
        };
        match event {
            ManagerEvent::IsPowered { responder } => {
                let _ = responder.send(Ok(self.is_powered()));
            }
            ManagerEvent::IsAdvertising { responder } => {
                let _ = responder.send(Ok(self.is_advertising()));
            }
            ManagerEvent::StartAdvertising {
                name,
                uuids,
                responder,
            } => {
                let _ = responder.send(self.start_advertising(&name, &uuids).await);
            }
            ManagerEvent::StopAdvertising { responder } => {
                let _ = responder.send(Ok(self.stop_advertising()));
            }
            ManagerEvent::AddService { service, responder } => {
                let _ = responder.send(self.add_service(&service).await);
            }
            ManagerEvent::UpdateCharacteristic {
                characteristic,
                value,
                responder,
            } => {
                let _ = responder.send(self.update_characteristic(characteristic, value).await);
            }
        }
        true
    }

    fn is_powered(&self) -> bool {
        unsafe {
            let state = self.cb_peripheral_manager.state();
            state == CBManagerState::PoweredOn
        }
    }

    async fn start_advertising(&self, name: &str, uuids: &[Uuid]) -> Result<(), Error> {
        let receiver = self.peripheral_delegate.begin_advertisement_wait()?;

        // BlueLink 补丁（v1.5.3）：BLE 传统主广播包（ADV_IND）仅 31 字节（Flags 3B +
        // 128-bit Service UUID 18B + LocalName 头 2B = 23B，仅余 8 字节）。macOS 12–15
        // CoreBluetooth 不再把超长名称放进 SCAN_RSP，而是直接整段丢弃，导致 Windows
        // 扫描端永远收到空名称（全显示「未知设备」）。存在 128-bit UUID 时按 UTF-8 字符
        // 边界裁至 ≤8 字节，确保名称 100% 落入 ADV_IND 主广播包。
        let has_128bit_uuid = uuids.iter().any(|u| {
            let b = u.as_bytes();
            !(b[0] == 0x00
                && b[1] == 0x00
                && b[4..] == [0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb])
        });
        let max_bytes = if has_128bit_uuid { 8 } else { 26 };
        let trimmed = name.trim();
        let adv_name = if trimmed.is_empty() {
            "Mac".to_string()
        } else if trimmed.len() <= max_bytes {
            trimmed.to_string()
        } else {
            let mut end = 0usize;
            for (idx, ch) in trimmed.char_indices() {
                let next = idx + ch.len_utf8();
                if next > max_bytes {
                    break;
                }
                end = next;
            }
            let cut = trimmed[..end].trim();
            if cut.is_empty() && !trimmed.is_empty() {
                "Mac".to_string()
            } else {
                cut.to_string()
            }
        };

        let mut keys: Vec<&NSString> = vec![];
        let mut objects: Vec<Retained<AnyObject>> = vec![];

        unsafe {
            if !adv_name.is_empty() {
                keys.push(CBAdvertisementDataLocalNameKey);
                objects.push(Retained::cast(NSString::from_str(&adv_name)));
            }

            keys.push(CBAdvertisementDataServiceUUIDsKey);
            objects.push(Retained::cast(NSArray::from_vec(
                uuids.iter().map(|u| uuid_to_cbuuid(*u)).collect(),
            )));
        }

        let advertising_data: Retained<NSDictionary<NSString, AnyObject>> =
            NSDictionary::from_vec(&keys, objects);

        unsafe {
            self.cb_peripheral_manager
                .startAdvertising(Some(&advertising_data));
        }

        self.peripheral_delegate
            .await_advertisement_started(receiver)
            .await
    }

    fn stop_advertising(&self) {
        unsafe {
            self.cb_peripheral_manager.stopAdvertising();
        }
    }

    fn is_advertising(&self) -> bool {
        unsafe { self.cb_peripheral_manager.isAdvertising() }
    }

    async fn update_characteristic(
        &mut self,
        characteristic: Uuid,
        value: Vec<u8>,
    ) -> Result<(), Error> {
        let char = self.cached_characteristics.get(&characteristic).ok_or_else(|| {
            Error::from_string(
                format!("Characteristic not found: {characteristic}"),
                ErrorType::CoreBluetooth,
            )
        })?;
        let ns_data = NSData::from_vec(value);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(4);
        loop {
            let ready = self.peripheral_delegate.ready_notify();
            let notified = ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let sent = unsafe {
                self.cb_peripheral_manager
                    .updateValue_forCharacteristic_onSubscribedCentrals(&ns_data, char, None)
            };
            if sent {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::from_string(
                    "Timeout waiting for CoreBluetooth subscriber queue".to_string(),
                    ErrorType::CoreBluetooth,
                ));
            }
            match tokio::time::timeout(remaining, notified).await {
                Ok(()) => continue,
                Err(_) => {
                    return Err(Error::from_string(
                        "Timeout waiting for CoreBluetooth subscriber queue".to_string(),
                        ErrorType::CoreBluetooth,
                    ));
                }
            }
        }
    }

    // Peripheral with cache value must only have Read permission, else it will crash
    // TODO: throw proper error, or catch Objc errors
    async fn add_service(&mut self, service: &Service) -> Result<(), Error> {
        let receiver = self.peripheral_delegate.begin_service_wait(service.uuid)?;

        unsafe {
            let mut characteristics: Vec<Retained<CBCharacteristic>> = Vec::new();

            for char in service.characteristics.iter() {
                let cb_char = parse_characteristic(char);
                characteristics.push(Retained::into_super(cb_char.clone()));
                self.cached_characteristics.insert(char.uuid, cb_char);
            }

            let mutable_service: Retained<CBMutableService> =
                CBMutableService::initWithType_primary(
                    CBMutableService::alloc(),
                    &uuid_to_cbuuid(service.uuid),
                    service.primary,
                );

            if !characteristics.is_empty() {
                let chars = NSArray::from_vec(characteristics);
                mutable_service.setCharacteristics(Some(&chars));
            }

            self.cb_peripheral_manager.addService(&mutable_service);
        }

        self.peripheral_delegate
            .await_service_added(service.uuid, receiver)
            .await
    }
}

pub fn is_authorized() -> bool {
    let authorization = unsafe { CBManager::authorization_class() };
    authorization != CBManagerAuthorization::Restricted
        && authorization != CBManagerAuthorization::Denied
}
