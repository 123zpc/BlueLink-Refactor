use super::mac_extensions::UuidExtension;
use crate::{
    error::{Error, ErrorType},
    gatt::peripheral_event::{
        PeripheralEvent, PeripheralRequest, ReadRequestResponse, RequestResponse,
        WriteRequestResponse,
    },
};
use objc2::{declare_class, msg_send_id, mutability, rc::Retained, ClassType, DeclaredClass};
use objc2_core_bluetooth::{
    CBATTError, CBATTRequest, CBCentral, CBCharacteristic, CBManagerState, CBPeripheralManager,
    CBPeripheralManagerDelegate, CBService,
};
use objc2_foundation::{NSArray, NSData, NSError, NSObject, NSObjectProtocol};
use std::{
    collections::HashMap,
    fmt::Debug,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc::Sender, oneshot, Notify};
use tokio::time::{timeout, Duration};
use uuid::Uuid;

pub struct IVars {
    pub sender: Sender<PeripheralEvent>,
    pub services_resolver: Arc<Mutex<HashMap<Uuid, oneshot::Sender<Option<String>>>>>,
    pub advertisement_resolver: Arc<Mutex<Option<oneshot::Sender<Option<String>>>>>,
    pub ready_notify: Arc<Notify>,
}

declare_class!(
    #[derive(Debug)]
    pub struct PeripheralDelegate;

    unsafe impl ClassType for PeripheralDelegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "PeripheralManagerDelegate";
    }

    impl DeclaredClass for PeripheralDelegate {
        type Ivars = IVars;
    }

    unsafe impl NSObjectProtocol for PeripheralDelegate {}

    unsafe impl CBPeripheralManagerDelegate for PeripheralDelegate {
        #[method(peripheralManagerDidUpdateState:)]
        fn delegate_peripheralmanagerdidupdatestate(&self, peripheral: &CBPeripheralManager) {
            let state = unsafe { peripheral.state() };
            self.send_event(PeripheralEvent::StateUpdate {
                is_powered: state == CBManagerState::PoweredOn,
            });
        }

        #[method(peripheralManagerDidStartAdvertising:error:)]
        fn delegate_peripheralmanagerdidstartadvertising_error(
            &self,
            _: &CBPeripheralManager,
            error: Option<&NSError>,
        ) {
            let error_desc = error.map(|e| e.localizedDescription().to_string());
            log::debug!("Advertising, Error: {error_desc:?}");
            let sender_opt = {
                let mut resolver = self
                    .ivars()
                    .advertisement_resolver
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                resolver.take()
            };
            if let Some(sender) = sender_opt {
                let _ = sender.send(error_desc);
            }
        }

        #[method(peripheralManager:didAddService:error:)]
        fn delegate_peripheralmanager_didaddservice_error(
            &self,
            _: &CBPeripheralManager,
            service: &CBService,
            error: Option<&NSError>,
        ) {
            let error_desc = error.map(|e| e.localizedDescription().to_string());
            log::debug!("AddServices, Error: {error_desc:?}");
            let sender_opt = {
                let mut resolver = self
                    .ivars()
                    .services_resolver
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                resolver.remove(&service.get_uuid())
            };
            if let Some(sender) = sender_opt {
                let _ = sender.send(error_desc);
            }
        }

        #[method(peripheralManager:central:didSubscribeToCharacteristic:)]
        fn delegate_peripheralmanager_central_didsubscribetocharacteristic(
            &self,
            _: &CBPeripheralManager,
            central: &CBCentral,
            characteristic: &CBCharacteristic,
        ) {
            unsafe {
                let Some(service) = characteristic.service() else {
                    return;
                };
                self.send_event(PeripheralEvent::CharacteristicSubscriptionUpdate {
                    request: PeripheralRequest {
                        client: central.identifier().to_string(),
                        service: service.get_uuid(),
                        characteristic: characteristic.get_uuid(),
                    },
                    subscribed: true,
                });
            }
        }

        #[method(peripheralManager:central:didUnsubscribeFromCharacteristic:)]
        fn delegate_peripheralmanager_central_didunsubscribefromcharacteristic(
            &self,
            _: &CBPeripheralManager,
            central: &CBCentral,
            characteristic: &CBCharacteristic,
        ) {
            unsafe {
                let Some(service) = characteristic.service() else {
                    return;
                };
                self.send_event(PeripheralEvent::CharacteristicSubscriptionUpdate {
                    request: PeripheralRequest {
                        client: central.identifier().to_string(),
                        service: service.get_uuid(),
                        characteristic: characteristic.get_uuid(),
                    },
                    subscribed: false,
                });
            }
        }

        #[method(peripheralManager:didReceiveReadRequest:)]
        fn delegate_peripheralmanager_didreceivereadrequest(
            &self,
            manager: &CBPeripheralManager,
            request: &CBATTRequest,
        ) {
            unsafe {
                let characteristic = request.characteristic();
                let Some(service) = characteristic.service() else {
                    manager.respondToRequest_withResult(request, CBATTError::InvalidHandle);
                    return;
                };
                let central = request.central();

                self.send_read_request(
                    PeripheralRequest {
                        client: central.identifier().to_string(),
                        service: service.get_uuid(),
                        characteristic: characteristic.get_uuid(),
                    },
                    manager,
                    request,
                );
            }
        }

        #[method(peripheralManager:didReceiveWriteRequests:)]
        fn delegate_peripheralmanager_didreceivewriterequests(
            &self,
            manager: &CBPeripheralManager,
            requests: &NSArray<CBATTRequest>,
        ) {
            let mut first_request: Option<&CBATTRequest> = None;
            let mut final_error = CBATTError::Success;
            for request in requests {
                if first_request.is_none() {
                    first_request = Some(request);
                }
                unsafe {
                    let characteristic = request.characteristic();
                    let Some(service) = characteristic.service() else {
                        final_error = CBATTError::InvalidHandle;
                        break;
                    };
                    let value: Vec<u8> = request
                        .value()
                        .map(|ns_data| ns_data.bytes().to_vec())
                        .unwrap_or_default();
                    let central = request.central();

                    let err = self.send_write_request(
                        PeripheralRequest {
                            client: central.identifier().to_string(),
                            service: service.get_uuid(),
                            characteristic: characteristic.get_uuid(),
                        },
                        request.offset() as u64,
                        value,
                    );
                    if err != CBATTError::Success {
                        final_error = err;
                        break;
                    }
                }
            }
            if let Some(first) = first_request {
                unsafe {
                    manager.respondToRequest_withResult(first, final_error);
                }
            }
        }

        #[method(peripheralManagerIsReadyToUpdateSubscribers:)]
        fn delegate_peripheralmanagerisreadytoupdatesubscribers(
            &self,
            _: &CBPeripheralManager,
        ) {
            self.ivars().ready_notify.notify_one();
        }
    }
);

impl PeripheralDelegate {
    pub fn new(sender: Sender<PeripheralEvent>) -> Retained<PeripheralDelegate> {
        let this = PeripheralDelegate::alloc().set_ivars(IVars {
            sender,
            services_resolver: Arc::new(Mutex::new(HashMap::new())),
            advertisement_resolver: Arc::new(Mutex::new(None)),
            ready_notify: Arc::new(Notify::new()),
        });
        unsafe { msg_send_id![super(this), init] }
    }

    pub fn ready_notify(&self) -> Arc<Notify> {
        self.ivars().ready_notify.clone()
    }

    /// Pre-register advertisement waiter BEFORE calling `startAdvertising:`
    /// so fast Apple Silicon GCD callbacks cannot race ahead of waiter setup.
    pub fn begin_advertisement_wait(&self) -> Result<oneshot::Receiver<Option<String>>, Error> {
        let mut resolver = self
            .ivars()
            .advertisement_resolver
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if resolver.is_some() {
            return Err(Error::from_string(
                "Already in progress".to_string(),
                ErrorType::CoreBluetooth,
            ));
        }
        let (sender, receiver) = oneshot::channel::<Option<String>>();
        *resolver = Some(sender);
        Ok(receiver)
    }

    /// Wait for delegate to confirm advertisement started successfully.
    pub async fn await_advertisement_started(
        &self,
        receiver: oneshot::Receiver<Option<String>>,
    ) -> Result<(), Error> {
        let event = timeout(Duration::from_secs(5), receiver).await;
        {
            let mut resolver = self
                .ivars()
                .advertisement_resolver
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *resolver = None;
        }
        self.resolve_event(event)
    }

    /// Pre-register service waiter BEFORE calling `addService:`
    /// so fast Apple Silicon GCD callbacks cannot race ahead of waiter setup.
    pub fn begin_service_wait(
        &self,
        service: Uuid,
    ) -> Result<oneshot::Receiver<Option<String>>, Error> {
        let mut resolver = self
            .ivars()
            .services_resolver
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if resolver.contains_key(&service) {
            return Err(Error::from_string(
                "Already in progress".to_string(),
                ErrorType::CoreBluetooth,
            ));
        }
        let (sender, receiver) = oneshot::channel::<Option<String>>();
        resolver.insert(service, sender);
        Ok(receiver)
    }

    /// Wait for delegate to confirm service was added successfully.
    pub async fn await_service_added(
        &self,
        service: Uuid,
        receiver: oneshot::Receiver<Option<String>>,
    ) -> Result<(), Error> {
        let event = timeout(Duration::from_secs(5), receiver).await;
        {
            let mut resolver = self
                .ivars()
                .services_resolver
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            resolver.remove(&service);
        }
        self.resolve_event(event)
    }

    fn resolve_event(
        &self,
        event: Result<
            Result<Option<String>, oneshot::error::RecvError>,
            tokio::time::error::Elapsed,
        >,
    ) -> Result<(), Error> {
        let event = match event {
            Ok(Ok(event)) => event,
            Ok(Err(e)) => {
                return Err(Error::from_string(
                    format!("Channel error while waiting: {}", e),
                    ErrorType::CoreBluetooth,
                ));
            }
            Err(_) => {
                return Err(Error::from_string(
                    "Timeout waiting for event".to_string(),
                    ErrorType::CoreBluetooth,
                ));
            }
        };

        if let Some(error) = event {
            return Err(Error::from_string(error, ErrorType::CoreBluetooth));
        }

        Ok(())
    }
}

/// Event handler
impl PeripheralDelegate {
    fn send_event(&self, event: PeripheralEvent) {
        let sender = self.ivars().sender.clone();
        futures::executor::block_on(async {
            if let Err(e) = sender.send(event).await {
                log::error!("Error sending delegate event: {}", e);
            }
        });
    }

    fn send_read_request(
        &self,
        peripheral_request: PeripheralRequest,
        manager: &CBPeripheralManager,
        request: &CBATTRequest,
    ) {
        let sender = self.ivars().sender.clone();
        unsafe {
            futures::executor::block_on(async {
                let (resp_tx, resp_rx) = oneshot::channel::<ReadRequestResponse>();

                if let Err(e) = sender
                    .send(PeripheralEvent::ReadRequest {
                        request: peripheral_request,
                        offset: request.offset() as u64,
                        responder: resp_tx,
                    })
                    .await
                {
                    log::error!("Error sending delegate event: {}", e);
                    manager.respondToRequest_withResult(request, CBATTError::UnlikelyError);
                    return;
                }

                let mut cb_att_error = CBATTError::InvalidHandle;
                if let Ok(result) = resp_rx.await {
                    cb_att_error = result.response.to_cb_error();
                    request.setValue(Some(&NSData::from_vec(result.value)));
                }
                manager.respondToRequest_withResult(request, cb_att_error);
            });
        };
    }

    fn send_write_request(
        &self,
        peripheral_request: PeripheralRequest,
        offset: u64,
        value: Vec<u8>,
    ) -> CBATTError {
        let sender = self.ivars().sender.clone();
        futures::executor::block_on(async {
            let (resp_tx, resp_rx) = oneshot::channel::<WriteRequestResponse>();

            if let Err(e) = sender
                .send(PeripheralEvent::WriteRequest {
                    request: peripheral_request,
                    value,
                    offset,
                    responder: resp_tx,
                })
                .await
            {
                log::error!("Error sending delegate event: {}", e);
                return CBATTError::UnlikelyError;
            }

            if let Ok(result) = resp_rx.await {
                result.response.to_cb_error()
            } else {
                CBATTError::InvalidHandle
            }
        })
    }
}

impl RequestResponse {
    fn to_cb_error(self) -> CBATTError {
        match self {
            RequestResponse::Success => CBATTError::Success,
            RequestResponse::InvalidHandle => CBATTError::InvalidHandle,
            RequestResponse::RequestNotSupported => CBATTError::RequestNotSupported,
            RequestResponse::InvalidOffset => CBATTError::InvalidOffset,
            RequestResponse::UnlikelyError => CBATTError::UnlikelyError,
        }
    }
}
