//! Passive summaries for exact bootstrap java.util.Optional instances.

use crate::{
    jdwp::{tag, FieldInfo, Value, Vm},
    variables::{primitive_display, quote},
};

pub(crate) const SIGNATURE: &str = "Ljava/util/Optional;";
const MAX_STRING_UNITS: i32 = 256;

fn instance_field(fields: &[FieldInfo], name: &str, signature: &str) -> Option<u64> {
    fields
        .iter()
        .find(|f| f.name == name && f.signature == signature && !f.is_static())
        .map(|f| f.id)
}

/// An unrecognized Optional layout retains the ordinary object label. A
/// non-null reference to an unfamiliar type is still known to be present.
pub(crate) fn summary(vm: &Vm, id: u64, class: u64) -> Option<String> {
    if vm.class_loader(class).ok()? != 0 {
        return None;
    }
    let fields = vm.fields(class).ok()?;
    let field = instance_field(&fields, "value", "Ljava/lang/Object;")?;
    match vm.object_values(id, &[field]).ok()?.as_slice() {
        [Value::Object { id: 0, .. }] => Some("empty".to_owned()),
        [Value::Object { id, .. }] => Some(match held_value(vm, *id) {
            Some(text) => format!("present={text}"),
            None => "present".to_owned(),
        }),
        _ => None,
    }
}

/// Never use arbitrary toString(), recursively describe a contained object, or
/// trust an application-defined class with a similarly named primitive field.
fn held_value(vm: &Vm, id: u64) -> Option<String> {
    let class = vm.object_type(id).ok()?;
    let signature = vm.class_signature(class).ok()?;
    let expected = match signature.as_str() {
        "Ljava/lang/Byte;" => ("B", tag::BYTE),
        "Ljava/lang/Short;" => ("S", tag::SHORT),
        "Ljava/lang/Character;" => ("C", tag::CHAR),
        "Ljava/lang/Integer;" => ("I", tag::INT),
        "Ljava/lang/Long;" => ("J", tag::LONG),
        "Ljava/lang/Float;" => ("F", tag::FLOAT),
        "Ljava/lang/Double;" => ("D", tag::DOUBLE),
        "Ljava/lang/Boolean;" => ("Z", tag::BOOLEAN),
        "Ljava/lang/String;" => {
            if vm.class_loader(class).ok()? != 0 {
                return None;
            }
            return Some(quote(&bounded_string(vm, id, class)?));
        }
        _ => return None,
    };
    if vm.class_loader(class).ok()? != 0 {
        return None;
    }
    let fields = vm.fields(class).ok()?;
    let field = instance_field(&fields, "value", expected.0)?;
    let values = vm.object_values(id, &[field]).ok()?;
    let [value] = values.as_slice() else {
        return None;
    };
    if value.tag() != expected.1 {
        return None;
    }
    primitive_display(value).map(|(text, _)| text)
}

/// Recognize the OpenJDK char[] and compact-string layouts. Decode only a
/// bounded backing array rather than fetching arbitrarily large target strings.
/// Ill-formed UTF-16 is not silently replaced with a different displayed value.
fn bounded_string(vm: &Vm, id: u64, class: u64) -> Option<String> {
    let fields = vm.fields(class).ok()?;
    // These fields would indicate a layout using a slice of the backing array.
    if fields
        .iter()
        .any(|f| !f.is_static() && matches!(f.name.as_str(), "offset" | "count"))
    {
        return None;
    }
    let (array, coder) = if let Some(value) = instance_field(&fields, "value", "[C") {
        let values = vm.object_values(id, &[value]).ok()?;
        let [value] = values.as_slice() else {
            return None;
        };
        (value.object_id()?, None)
    } else {
        let value = instance_field(&fields, "value", "[B")?;
        let coder = instance_field(&fields, "coder", "B")?;
        let values = vm.object_values(id, &[value, coder]).ok()?;
        let [value, Value::Byte(coder @ (0 | 1))] = values.as_slice() else {
            return None;
        };
        (value.object_id()?, Some(*coder))
    };
    let array_type = vm.class_signature(vm.object_type(array).ok()?).ok()?;
    if array_type != if coder.is_some() { "[B" } else { "[C" } {
        return None;
    }
    let length = vm.array_length(array).ok()?;
    let units = match coder {
        None | Some(0) => length,
        Some(1) if length % 2 == 0 => length / 2,
        _ => return None,
    };
    if !(0..=MAX_STRING_UNITS).contains(&units) {
        return None;
    }
    if length == 0 {
        return Some(String::new());
    }
    let values = vm.array_values(array, 0, length).ok()?;
    if values.len() != length as usize {
        return None;
    }
    let units = match coder {
        None => values
            .iter()
            .map(|v| match v {
                Value::Char(c) => Some(*c),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        Some(0) => values
            .iter()
            .map(|v| match v {
                Value::Byte(b) => Some(*b as u8 as u16),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        Some(1) => {
            // The byte order belongs to the target VM, not the adapter host.
            let little_endian = utf16_little_endian(vm)?;
            values
                .chunks(2)
                .map(|pair| match pair {
                    [Value::Byte(a), Value::Byte(b)] => {
                        let bytes = [*a as u8, *b as u8];
                        Some(if little_endian {
                            u16::from_le_bytes(bytes)
                        } else {
                            u16::from_be_bytes(bytes)
                        })
                    }
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?
        }
        _ => return None,
    };
    String::from_utf16(&units).ok()
}

/// Inspect only an already-initialized bootstrap StringUTF16 class. Never load
/// or initialize a target class to discover its endian-dependent representation.
fn utf16_little_endian(vm: &Vm) -> Option<bool> {
    const INITIALIZED: i32 = 4;
    let mut classes = vm
        .classes_by_signature("Ljava/lang/StringUTF16;")
        .ok()?
        .into_iter()
        .filter(|&(_, class, status)| {
            status & INITIALIZED != 0 && vm.class_loader(class).ok() == Some(0)
        });
    let (_, class, _) = classes.next()?;
    if classes.next().is_some() {
        return None;
    }
    let fields = vm.fields(class).ok()?;
    let shift = |name: &str| {
        fields
            .iter()
            .find(|f| f.name == name && f.signature == "I" && f.is_static() && f.is_final())
            .map(|f| f.id)
    };
    match vm
        .static_values(class, &[shift("HI_BYTE_SHIFT")?, shift("LO_BYTE_SHIFT")?])
        .ok()?
        .as_slice()
    {
        [Value::Int(0), Value::Int(8)] => Some(true),
        [Value::Int(8), Value::Int(0)] => Some(false),
        _ => None,
    }
}
