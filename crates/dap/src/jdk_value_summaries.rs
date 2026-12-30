//! Passive object summaries for exact bootstrap JDK UUID and atomic holders.

use crate::jdwp::{Value, Vm};

const UUID: &str = "Ljava/util/UUID;";
const ATOMIC_INTEGER: &str = "Ljava/util/concurrent/atomic/AtomicInteger;";
const ATOMIC_LONG: &str = "Ljava/util/concurrent/atomic/AtomicLong;";
const ATOMIC_BOOLEAN: &str = "Ljava/util/concurrent/atomic/AtomicBoolean;";

pub(crate) fn supported(signature: &str) -> bool {
    matches!(
        signature,
        UUID | ATOMIC_INTEGER | ATOMIC_LONG | ATOMIC_BOOLEAN
    )
}

/// Only inspect fields declared directly by the exact bootstrap class. A failed
/// read, unfamiliar field layout or unrecognized value retains the object label.
pub(crate) fn summary(vm: &Vm, id: u64, class: u64, signature: &str) -> Option<String> {
    if !supported(signature) || vm.class_loader(class).ok()? != 0 {
        return None;
    }
    let fields = vm.fields(class).ok()?;
    let field = |name: &str, signature: &str| {
        fields
            .iter()
            .find(|f| f.name == name && f.signature == signature && !f.is_static())
            .map(|f| f.id)
    };
    let ids = match signature {
        UUID => vec![field("mostSigBits", "J")?, field("leastSigBits", "J")?],
        ATOMIC_INTEGER | ATOMIC_BOOLEAN => vec![field("value", "I")?],
        ATOMIC_LONG => vec![field("value", "J")?],
        _ => return None,
    };
    let values = vm.object_values(id, &ids).ok()?;
    match (signature, values.as_slice()) {
        (UUID, [Value::Long(most), Value::Long(least)]) => {
            Some(uuid_display(*most as u64, *least as u64))
        }
        (ATOMIC_INTEGER, [Value::Int(value)]) => Some(value.to_string()),
        (ATOMIC_LONG, [Value::Long(value)]) => Some(value.to_string()),
        // AtomicBoolean stores the boolean as a volatile int. Do not guess
        // the meaning of noncanonical or malformed field contents.
        (ATOMIC_BOOLEAN, [Value::Int(0)]) => Some("false".to_owned()),
        (ATOMIC_BOOLEAN, [Value::Int(1)]) => Some("true".to_owned()),
        _ => None,
    }
}

fn uuid_display(most: u64, least: u64) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        most >> 32,
        (most >> 16) & 0xffff,
        most & 0xffff,
        least >> 48,
        least & 0xffff_ffff_ffff,
    )
}
