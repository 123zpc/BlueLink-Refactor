use objc2::rc::Retained;
use objc2_core_bluetooth::{CBCharacteristic, CBService, CBUUID};
use objc2_foundation::NSString;
use uuid::Uuid;

pub fn uuid_to_cbuuid(uuid: Uuid) -> Retained<CBUUID> {
    unsafe { CBUUID::UUIDWithString(&NSString::from_str(&uuid.to_string())) }
}

pub trait UuidExtension {
    fn get_uuid(self) -> Uuid;
}

impl UuidExtension for &CBService {
    fn get_uuid(self) -> Uuid {
        unsafe { self.UUID().get_uuid() }
    }
}

impl UuidExtension for &CBCharacteristic {
    fn get_uuid(self) -> Uuid {
        unsafe { self.UUID().get_uuid() }
    }
}

impl UuidExtension for &CBUUID {
    fn get_uuid(self) -> Uuid {
        let uuid_str = unsafe { self.UUIDString() }.to_string();
        let trimmed = uuid_str.trim();
        if let Ok(u) = Uuid::parse_str(trimmed) {
            return u;
        }
        let expanded = match trimmed.len() {
            4 => format!("0000{trimmed}-0000-1000-8000-00805f9b34fb"),
            8 => format!("{trimmed}-0000-1000-8000-00805f9b34fb"),
            _ => trimmed.to_string(),
        };
        Uuid::parse_str(&expanded).unwrap_or_else(|e| {
            log::error!("CoreBluetooth invalid CBUUID '{uuid_str}': {e}");
            Uuid::nil()
        })
    }
}
