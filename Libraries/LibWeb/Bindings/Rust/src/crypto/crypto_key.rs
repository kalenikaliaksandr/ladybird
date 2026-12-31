/*
 * Copyright (c) 2023, stelar7 <dudedbz@gmail.com>
 * Copyright (c) 2024, Andrew Kaster <akaster@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::cell::{Cell, RefCell};

use ak::{Utf16String, Utf16StringUnits};
use libcrypto_rust::{HandleTag, KeyHandle, OkpCurve};
use libjs_rust::api::{
    Array, CellRoot, ErrorKind, ErrorType, GcRefCell, IntegrityLevel, MarkedVec, Must, Object, PrimitiveString,
    PropertyKey, Trace, Value, Vm,
};

use crate::bindings::conversions::create_uint8_array;
use crate::bindings::interface::{InterfaceCell, Ref, Wrappable, allocate, create_dictionary_object};
use crate::bindings::realm_data::wrapper_world_of;
use crate::bindings::setlike::WorldEntries;
use crate::bindings::structured_data::{Serializable, SerializationReader, SerializationWriter};
use crate::bindings::world::{self, BrandedCallContext, StoredValue, ToWorldValue, with_call_context};
use crate::bindings::wrapper_world::WrapperWorld;
use crate::bindings::{Exception, WebIdlResult};
use crate::crypto::crypto_algorithms::hybrid_kem_kind_from_name;
use crate::snapshot::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum KeyType {
    Public,
    Private,
    Secret,
}

const KEY_TYPE_VALUES: [KeyType; 3] = [KeyType::Public, KeyType::Private, KeyType::Secret];

#[derive(Clone, Copy, PartialEq, Eq, Trace)]
#[repr(u8)]
pub(crate) enum KeyUsage {
    Encrypt,
    Decrypt,
    Sign,
    Verify,
    DeriveKey,
    DeriveBits,
    WrapKey,
    UnwrapKey,
    EncapsulateKey,
    EncapsulateBits,
    DecapsulateKey,
    DecapsulateBits,
}

const KEY_USAGE_VALUES: [KeyUsage; 12] = [
    KeyUsage::Encrypt,
    KeyUsage::Decrypt,
    KeyUsage::Sign,
    KeyUsage::Verify,
    KeyUsage::DeriveKey,
    KeyUsage::DeriveBits,
    KeyUsage::WrapKey,
    KeyUsage::UnwrapKey,
    KeyUsage::EncapsulateKey,
    KeyUsage::EncapsulateBits,
    KeyUsage::DecapsulateKey,
    KeyUsage::DecapsulateBits,
];

#[derive(Clone)]
pub(crate) enum InternalAlgorithmData {
    Key {
        name: Utf16String,
    },
    Rsa {
        name: Utf16String,
        modulus_length: u32,
        public_exponent: Vec<u8>,
    },
    RsaHashed {
        name: Utf16String,
        modulus_length: u32,
        public_exponent: Vec<u8>,
        hash: Utf16String,
    },
    Ec {
        name: Utf16String,
        named_curve: Utf16String,
    },
    Aes {
        name: Utf16String,
        length: u16,
    },
    Hmac {
        name: Utf16String,
        hash: Utf16String,
        length: u32,
    },
    Kmac {
        name: Utf16String,
        length: u32,
    },
}

impl InternalAlgorithmData {
    fn name(&self) -> &Utf16String {
        match self {
            Self::Key { name }
            | Self::Rsa { name, .. }
            | Self::RsaHashed { name, .. }
            | Self::Ec { name, .. }
            | Self::Aes { name, .. }
            | Self::Hmac { name, .. }
            | Self::Kmac { name, .. } => name,
        }
    }
}

/// The algorithm object that the wrapper of the key in a wrapper world returns, which is an object of that world. It
/// keeps the realm of the object alive, and with it the world.
#[derive(Trace)]
struct CachedAlgorithmObject {
    world: WrapperWorld,
    object: StoredValue,
}

#[derive(Trace)]
pub(crate) struct CryptoKey {
    #[gc(untraced)]
    r#type: Cell<Option<KeyType>>,
    #[gc(untraced)]
    extractable: Cell<bool>,
    #[gc(untraced)]
    algorithm: RefCell<InternalAlgorithmData>,
    #[gc(untraced)]
    key_usages: RefCell<Vec<KeyUsage>>,
    #[gc(untraced)]
    handle: KeyHandle,
    cached_algorithm_objects: GcRefCell<Vec<CachedAlgorithmObject>>,
    cached_usages_objects: WorldEntries<Object>,
}

impl Wrappable for CryptoKey {}

fn create_key_algorithm_object(cx: &BrandedCallContext<'_>, name: &Utf16String) -> WebIdlResult<Gc<Object>> {
    let object = create_dictionary_object(cx);
    object.create_data_property_or_throw(
        cx.vm(),
        const { &PropertyKey::from_constant_string("name") },
        Value::from_utf16_string(cx.vm(), name.clone()),
    )?;
    Ok(object)
}

fn create_algorithm_object(cx: &BrandedCallContext<'_>, algorithm: &InternalAlgorithmData) -> WebIdlResult<Gc<Object>> {
    let vm = cx.vm();
    match algorithm {
        InternalAlgorithmData::Key { name } => create_key_algorithm_object(cx, name),
        InternalAlgorithmData::Rsa {
            name,
            modulus_length,
            public_exponent,
        } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                &PropertyKey::from_utf8("modulusLength"),
                Value::from_f64(f64::from(*modulus_length)),
            )?;
            object.create_data_property_or_throw(
                vm,
                &PropertyKey::from_utf8("publicExponent"),
                Value::from_object(create_uint8_array(cx, public_exponent)?),
            )?;
            Ok(object)
        }
        InternalAlgorithmData::RsaHashed {
            name,
            modulus_length,
            public_exponent,
            hash,
        } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                &PropertyKey::from_utf8("modulusLength"),
                Value::from_f64(f64::from(*modulus_length)),
            )?;
            object.create_data_property_or_throw(
                vm,
                &PropertyKey::from_utf8("publicExponent"),
                Value::from_object(create_uint8_array(cx, public_exponent)?),
            )?;
            object.create_data_property_or_throw(
                vm,
                const { &PropertyKey::from_constant_string("hash") },
                Value::from_object(create_key_algorithm_object(cx, hash)?),
            )?;
            Ok(object)
        }
        InternalAlgorithmData::Ec { name, named_curve } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                &PropertyKey::from_utf8("namedCurve"),
                Value::from_utf16_string(vm, named_curve.clone()),
            )?;
            Ok(object)
        }
        InternalAlgorithmData::Aes { name, length } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                const { &PropertyKey::from_constant_string("length") },
                Value::from_i32(i32::from(*length)),
            )?;
            Ok(object)
        }
        InternalAlgorithmData::Hmac { name, hash, length } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                const { &PropertyKey::from_constant_string("hash") },
                Value::from_object(create_key_algorithm_object(cx, hash)?),
            )?;
            object.create_data_property_or_throw(
                vm,
                const { &PropertyKey::from_constant_string("length") },
                Value::from_f64(f64::from(*length)),
            )?;
            Ok(object)
        }
        InternalAlgorithmData::Kmac { name, length } => {
            let object = create_key_algorithm_object(cx, name)?;
            object.create_data_property_or_throw(
                vm,
                const { &PropertyKey::from_constant_string("length") },
                Value::from_f64(f64::from(*length)),
            )?;
            Ok(object)
        }
    }
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the generated bindings can propagate exceptions from every getter"
)]
impl CryptoKey {
    pub(crate) fn create(vm: &Vm, handle: KeyHandle) -> Ref<Self> {
        allocate(vm, |_| Self {
            r#type: Cell::new(None),
            extractable: Cell::new(false),
            algorithm: RefCell::new(InternalAlgorithmData::Key {
                name: Utf16String::default(),
            }),
            key_usages: RefCell::default(),
            handle,
            cached_algorithm_objects: GcRefCell::default(),
            cached_usages_objects: WorldEntries::default(),
        })
    }

    pub(crate) fn from_byte_handle(vm: &Vm, bytes: &[u8]) -> Ref<Self> {
        Self::create(vm, KeyHandle::from_secret_bytes(bytes))
    }

    pub(crate) fn byte_handle_bytes(&self) -> &[u8] {
        self.handle.secret_bytes()
    }

    pub(crate) fn handle(&self) -> &KeyHandle {
        &self.handle
    }

    pub(crate) fn internal_algorithm(&self) -> core::cell::Ref<'_, InternalAlgorithmData> {
        self.algorithm.borrow()
    }

    pub(crate) fn internal_usages(&self) -> core::cell::Ref<'_, [KeyUsage]> {
        core::cell::Ref::map(self.key_usages.borrow(), Vec::as_slice)
    }

    pub(crate) fn is_extractable(&self) -> bool {
        self.extractable.get()
    }

    pub(crate) fn set_extractable(&self, extractable: bool) {
        self.extractable.set(extractable);
    }

    pub(crate) fn set_type(&self, key_type: KeyType) {
        self.r#type.set(Some(key_type));
    }

    pub(crate) fn set_algorithm(&self, algorithm: InternalAlgorithmData) {
        self.algorithm.replace(algorithm);
        self.cached_algorithm_objects.replace(Vec::new());
    }

    pub(crate) fn set_usages(&self, usages: Vec<KeyUsage>) {
        self.key_usages.replace(usages);
    }

    pub(crate) fn key_type(&self) -> KeyType {
        self.r#type
            .get()
            .expect("the key type is initialized before it is read")
    }

    pub(crate) fn extractable(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        Ok(self.extractable.get())
    }

    pub(crate) fn bindings_type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<KeyType> {
        Ok(self.key_type())
    }

    pub(crate) fn algorithm<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Value<'w>> {
        // NB: The key has one wrapper in each wrapper world, so the cache of each world is that of its wrapper.
        let world = wrapper_world_of(cx.vm(), cx.realm());
        let cached_object = self
            .cached_algorithm_objects
            .borrow()
            .iter()
            .find_map(|entry| (entry.world == world).then_some(entry.object));
        if let Some(object) = cached_object {
            return Ok(object.load(cx));
        }

        let object = StoredValue::from(Value::from_object(create_algorithm_object(
            cx,
            &self.algorithm.borrow(),
        )?));
        self.cached_algorithm_objects
            .borrow_mut(cx.vm())
            .push(CachedAlgorithmObject { world, object });
        Ok(object.load(cx))
    }

    pub(crate) fn usages<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Value<'w>> {
        let usages = self.cached_usages_objects.get_or_create(cx, || {
            let vm = cx.vm();
            let values = MarkedVec::new(vm);
            for usage in self.key_usages.borrow().iter() {
                values.push(Value::from_string(PrimitiveString::create_from_ascii(
                    vm,
                    KEY_USAGES[*usage as usize],
                )));
            }
            let usages = CellRoot::new(Array::create_from_list(vm, cx.realm(), &values));
            usages.cell().set_integrity_level(vm, IntegrityLevel::Frozen).must();
            usages.cell().upcast()
        });
        Ok(Value::from_object(usages).to_world_value(cx))
    }

    pub(crate) fn algorithm_name(&self) -> Utf16String {
        self.algorithm.borrow().name().clone()
    }
}

/// The identifiers by which a storage record holds a key type.
const KEY_TYPES: [&[u8]; 3] = [b"public", b"private", b"secret"];

/// The identifiers by which a storage record holds a key usage.
pub(super) const KEY_USAGES: [&[u8]; 12] = [
    b"encrypt",
    b"decrypt",
    b"sign",
    b"verify",
    b"deriveKey",
    b"deriveBits",
    b"wrapKey",
    b"unwrapKey",
    b"encapsulateKey",
    b"encapsulateBits",
    b"decapsulateKey",
    b"decapsulateBits",
];

/// The types of a serialized algorithm, which are part of the stable storage serialization format.
const ALGORITHM_KEY: u8 = 0;
const ALGORITHM_RSA: u8 = 1;
const ALGORITHM_RSA_HASHED: u8 = 2;
const ALGORITHM_EC: u8 = 3;
const ALGORITHM_AES: u8 = 4;
const ALGORITHM_HMAC: u8 = 5;
const ALGORITHM_KMAC: u8 = 6;

fn encode_identifier(serialized: &mut SerializationWriter, identifier: &[u8]) {
    serialized.write_utf16_string(&Utf16String::from_ascii(identifier));
}

/// The index of the identifier that a storage record holds.
fn decode_identifier(
    serialized: &mut SerializationReader,
    identifiers: &[&[u8]],
    unknown_message: &str,
) -> WebIdlResult<u8> {
    let identifier = serialized.read_utf16_string()?;
    identifiers
        .iter()
        .position(|candidate| identifier == Utf16String::from_ascii(candidate))
        .map(|index| u8::try_from(index).expect("an identifier list is short"))
        .ok_or_else(|| Exception::dom("DataCloneError", unknown_message))
}

impl Serializable for CryptoKey {
    fn serialization_steps(
        &self,
        _: &BrandedCallContext<'_>,
        serialized: &mut SerializationWriter,
        for_storage: bool,
    ) -> WebIdlResult<()> {
        // 1. Set serialized.[[Type]] to the [[type]] internal slot of value.
        let key_type = self.key_type() as u8;
        if for_storage {
            encode_identifier(serialized, KEY_TYPES[usize::from(key_type)]);
        } else {
            serialized.write_i32(i32::from(key_type));
        }

        // 2. Set serialized.[[Extractable]] to the [[extractable]] internal slot of value.
        serialized.write_bool(self.extractable.get());

        // 3. Set serialized.[[Algorithm]] to the sub-serialization of the [[algorithm]] internal slot of value.
        let algorithm = self.algorithm.borrow();
        serialized.write_u8(algorithm.serialized_type());
        serialized.write_utf16_string(algorithm.name());
        match &*algorithm {
            InternalAlgorithmData::Key { .. } => {}
            InternalAlgorithmData::Rsa {
                modulus_length,
                public_exponent,
                ..
            } => {
                serialized.write_u32(*modulus_length);
                serialized.write_bytes(public_exponent);
            }
            InternalAlgorithmData::RsaHashed {
                modulus_length,
                public_exponent,
                hash,
                ..
            } => {
                serialized.write_u32(*modulus_length);
                serialized.write_bytes(public_exponent);
                serialized.write_utf16_string(hash);
            }
            InternalAlgorithmData::Ec { named_curve, .. } => serialized.write_utf16_string(named_curve),
            InternalAlgorithmData::Aes { length, .. } => serialized.write_u16(*length),
            InternalAlgorithmData::Hmac { hash, length, .. } => {
                serialized.write_utf16_string(hash);
                serialized.write_u32(*length);
            }
            InternalAlgorithmData::Kmac { length, .. } => serialized.write_u32(*length),
        }

        // 4. Set serialized.[[Usages]] to the sub-serialization of the [[usages]] internal slot of value.
        let usages = self.key_usages.borrow();
        serialized.write_u64(usages.len() as u64);
        for &usage in usages.iter() {
            if for_storage {
                encode_identifier(serialized, KEY_USAGES[usage as usize]);
            } else {
                serialized.write_u8(usage as u8);
            }
        }

        // 5. Set serialized.[[Handle]] to the [[handle]] internal slot of value.
        // NB: An EC private key's first buffer is followed by a has-parameters flag, which is false, and a
        //     has-public-key flag, which is true, before its public key's buffers.
        let stored = self.handle().to_stored();
        serialized.write_u8(stored.tag as u8);
        for (index, buffer) in stored.buffers().iter().enumerate() {
            serialized.write_bytes(buffer);
            if index == 0 && stored.tag == HandleTag::EcPrivate {
                serialized.write_bool(false);
                serialized.write_bool(true);
            }
        }
        Ok(())
    }

    fn deserialization_steps(
        cx: &BrandedCallContext<'_>,
        serialized: &mut SerializationReader,
    ) -> WebIdlResult<Ref<Self>> {
        let for_storage = serialized.is_for_storage();

        // 1. Initialize the [[type]] internal slot of value to serialized.[[Type]].
        let r#type = if for_storage {
            decode_identifier(serialized, &KEY_TYPES, "Unknown structured serialize key type")?
        } else {
            u8::try_from(serialized.read_i32()?)
                .ok()
                .filter(|&r#type| usize::from(r#type) < KEY_TYPES.len())
                .ok_or_else(|| Exception::dom("DataCloneError", "Invalid structured serialize key type"))?
        };

        // 2. Initialize the [[extractable]] internal slot of value to serialized.[[Extractable]].
        let extractable = serialized.read_bool()?;

        // 3. Initialize the [[algorithm]] internal slot of value to the sub-deserialization of serialized.[[Algorithm]].
        let algorithm_type = serialized.read_u8()?;
        if algorithm_type > ALGORITHM_KMAC {
            return Err(Exception::dom("DataCloneError", "Invalid CryptoKey algorithm"));
        }
        let name = serialized.read_utf16_string()?;
        let (mut modulus_length, mut public_exponent, mut hash, mut named_curve, mut length) =
            (0, &[][..], Utf16String::default(), Utf16String::default(), 0);
        match algorithm_type {
            ALGORITHM_RSA | ALGORITHM_RSA_HASHED => {
                modulus_length = serialized.read_u32()?;
                public_exponent = serialized.read_borrowed_bytes()?;
                if algorithm_type == ALGORITHM_RSA_HASHED {
                    hash = serialized.read_utf16_string()?;
                }
            }
            ALGORITHM_EC => named_curve = serialized.read_utf16_string()?,
            ALGORITHM_AES => length = u32::from(serialized.read_u16()?),
            ALGORITHM_HMAC => {
                hash = serialized.read_utf16_string()?;
                length = serialized.read_u32()?;
            }
            ALGORITHM_KMAC => length = serialized.read_u32()?,
            ALGORITHM_KEY => {}
            _ => unreachable!("the type is that of an algorithm, as checked above"),
        }

        // 4. Initialize the [[usages]] internal slot of value to the sub-deserialization of serialized.[[Usages]].
        let usage_count = serialized.read_u64()?;
        let mut usages = Vec::new();
        for _ in 0..usage_count {
            let usage = if for_storage {
                decode_identifier(serialized, &KEY_USAGES, "Unknown structured serialize key usage")?
            } else {
                Some(serialized.read_u8()?)
                    .filter(|&usage| usize::from(usage) < KEY_USAGES.len())
                    .ok_or_else(|| Exception::dom("DataCloneError", "Invalid structured serialize key usage"))?
            };
            usages.push(KEY_USAGE_VALUES[usize::from(usage)]);
        }

        // 5. Initialize the [[handle]] internal slot of value to serialized.[[Handle]].
        let Ok(handle_tag) = HandleTag::try_from(serialized.read_u8()?) else {
            return Err(Exception::dom("DataCloneError", "Invalid CryptoKey handle tag"));
        };
        let mut buffers: Vec<&[u8]> = Vec::new();
        let (mut has_ec_parameters, mut ec_parameters, mut has_ec_public_key) = (false, Vec::new(), false);
        if handle_tag == HandleTag::EcPrivate {
            buffers.push(serialized.read_borrowed_bytes()?);
            has_ec_parameters = serialized.read_bool()?;
            if has_ec_parameters {
                let parameter_count = serialized.read_u64()?;
                for _ in 0..parameter_count {
                    ec_parameters.push(serialized.read_u32()?);
                }
            }
            has_ec_public_key = serialized.read_bool()?;
            if has_ec_public_key {
                buffers.push(serialized.read_borrowed_bytes()?);
                buffers.push(serialized.read_borrowed_bytes()?);
            }
        } else {
            for _ in 0..handle_tag.buffer_count() {
                buffers.push(serialized.read_borrowed_bytes()?);
            }
        }

        let okp_curve = okp_curve_from_name(&name);
        let key_type = KEY_TYPE_VALUES[usize::from(r#type)];
        let has_handle_of_another_type = match handle_tag {
            HandleTag::HybridKemPublic => key_type != KeyType::Public,
            HandleTag::HybridKemPrivate => key_type != KeyType::Private,
            _ => false,
        };
        if has_handle_of_another_type {
            return Err(Exception::dom("DataCloneError", "Invalid CryptoKey handle components"));
        }
        let Ok(handle) = KeyHandle::from_stored(
            handle_tag,
            &buffers,
            has_ec_parameters.then_some(ec_parameters.as_slice()),
            has_ec_public_key,
            okp_curve,
            hybrid_kem_kind_from_name(&name),
        ) else {
            return Err(Exception::dom("DataCloneError", "Invalid CryptoKey handle components"));
        };
        let key = Self::create(cx.vm(), handle);

        let mut public_exponent_bytes = Vec::new();
        if public_exponent_bytes.try_reserve_exact(public_exponent.len()).is_err() {
            return cx
                .vm()
                .throw_completion(ErrorKind::InternalError, ErrorType::OutOfMemory, &[])
                .map_err(Into::into);
        }
        public_exponent_bytes.extend_from_slice(public_exponent);
        key.r#type.set(Some(key_type));
        key.extractable.set(extractable);
        key.set_algorithm(match algorithm_type {
            ALGORITHM_KEY => InternalAlgorithmData::Key { name },
            ALGORITHM_RSA => InternalAlgorithmData::Rsa {
                name,
                modulus_length,
                public_exponent: public_exponent_bytes,
            },
            ALGORITHM_RSA_HASHED => InternalAlgorithmData::RsaHashed {
                name,
                modulus_length,
                public_exponent: public_exponent_bytes,
                hash,
            },
            ALGORITHM_EC => InternalAlgorithmData::Ec { name, named_curve },
            ALGORITHM_AES => InternalAlgorithmData::Aes {
                name,
                length: u16::try_from(length).expect("an AES key has a 16-bit length"),
            },
            ALGORITHM_HMAC => InternalAlgorithmData::Hmac { name, hash, length },
            ALGORITHM_KMAC => InternalAlgorithmData::Kmac { name, length },
            _ => unreachable!("the type is that of an algorithm, as checked above"),
        });
        key.set_usages(usages);
        Ok(key)
    }
}

fn okp_curve_from_name(name: &Utf16String) -> Option<OkpCurve> {
    [
        ("Ed25519", OkpCurve::Ed25519),
        ("Ed448", OkpCurve::Ed448),
        ("X25519", OkpCurve::X25519),
        ("X448", OkpCurve::X448),
    ]
    .into_iter()
    .find_map(|(curve_name, curve)| (*name == curve_name).then_some(curve))
}

impl InternalAlgorithmData {
    fn serialized_type(&self) -> u8 {
        match self {
            Self::Key { .. } => ALGORITHM_KEY,
            Self::Rsa { .. } => ALGORITHM_RSA,
            Self::RsaHashed { .. } => ALGORITHM_RSA_HASHED,
            Self::Ec { .. } => ALGORITHM_EC,
            Self::Aes { .. } => ALGORITHM_AES,
            Self::Hmac { .. } => ALGORITHM_HMAC,
            Self::Kmac { .. } => ALGORITHM_KMAC,
        }
    }
}

named_values!(KeyType {
    KeyType::Public => "public",
    KeyType::Private => "private",
    KeyType::Secret => "secret",
});

named_values!(KeyUsage {
    KeyUsage::Encrypt => "encrypt",
    KeyUsage::Decrypt => "decrypt",
    KeyUsage::Sign => "sign",
    KeyUsage::Verify => "verify",
    KeyUsage::DeriveKey => "deriveKey",
    KeyUsage::DeriveBits => "deriveBits",
    KeyUsage::WrapKey => "wrapKey",
    KeyUsage::UnwrapKey => "unwrapKey",
    KeyUsage::EncapsulateKey => "encapsulateKey",
    KeyUsage::EncapsulateBits => "encapsulateBits",
    KeyUsage::DecapsulateKey => "decapsulateKey",
    KeyUsage::DecapsulateBits => "decapsulateBits",
});

/// What the components of a key are.
#[derive(Clone, Copy)]
struct SavedKeyForm(HandleTag);

impl SavedKeyForm {
    fn all() -> impl Iterator<Item = Self> {
        (0..=u8::MAX).map_while(|tag| HandleTag::try_from(tag).ok().map(Self))
    }

    fn name(self) -> &'static str {
        match self.0 {
            HandleTag::Secret => "bytes",
            HandleTag::RsaPublic => "RSA public key: n, e",
            HandleTag::RsaPrivate => "RSA private key: n, d, e, p, q, dp, dq, qi",
            HandleTag::EcPublic => "elliptic curve public key: x, y",
            HandleTag::EcPrivate => "elliptic curve private key: d, x, y",
            HandleTag::MlDsaPublic => "ML-DSA public key",
            HandleTag::MlDsaPrivate => "ML-DSA private key: seed, public key, private key",
            HandleTag::MlKemPublic => "ML-KEM public key",
            HandleTag::MlKemPrivate => "ML-KEM private key: seed, public key, private key",
            HandleTag::OkpPublic => "octet key pair: x",
            HandleTag::OkpPrivate => "octet key pair: d",
            HandleTag::HybridKemPublic => "hybrid KEM public key",
            HandleTag::HybridKemPrivate => "hybrid KEM private key: seed, public key",
        }
    }
}

impl SnapshotField for SavedKeyForm {
    fn wire() -> Wire {
        Wire::Choice(
            Self::all()
                .map(|form| Field::new(form.name(), Wire::Record(Vec::new())))
                .collect(),
        )
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_unsigned(self.0 as u64);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let name = wire.choice(loader.read_index()?)?.0;
        Self::all()
            .find(|form| form.name() == name)
            .ok_or_else(|| Refusal::unknown_choice("a CryptoKey", name))
    }
}

/// The dictionaries of the standard that describe the algorithm of a key.
#[derive(Snapshot)]
enum SavedKeyAlgorithm {
    #[snapshot("KeyAlgorithm")]
    Key {
        #[snapshot("name")]
        name: Utf16String,
    },
    #[snapshot("RsaKeyAlgorithm")]
    Rsa {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("modulusLength")]
        modulus_length: u32,
        #[snapshot("publicExponent")]
        public_exponent: SavedBytes,
    },
    #[snapshot("RsaHashedKeyAlgorithm")]
    RsaHashed {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("modulusLength")]
        modulus_length: u32,
        #[snapshot("publicExponent")]
        public_exponent: SavedBytes,
        #[snapshot("hash")]
        hash: Utf16String,
    },
    #[snapshot("EcKeyAlgorithm")]
    Ec {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("namedCurve")]
        named_curve: Utf16String,
    },
    #[snapshot("AesKeyAlgorithm")]
    Aes {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("length")]
        length: u16,
    },
    #[snapshot("HmacKeyAlgorithm")]
    Hmac {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("hash")]
        hash: Utf16String,
        #[snapshot("length")]
        length: u32,
    },
    #[snapshot("KmacKeyAlgorithm")]
    Kmac {
        #[snapshot("name")]
        name: Utf16String,
        #[snapshot("length")]
        length: u32,
    },
}

impl From<InternalAlgorithmData> for SavedKeyAlgorithm {
    fn from(algorithm: InternalAlgorithmData) -> Self {
        use InternalAlgorithmData as Data;
        match algorithm {
            Data::Key { name } => Self::Key { name },
            Data::Rsa {
                name,
                modulus_length,
                public_exponent,
            } => Self::Rsa {
                name,
                modulus_length,
                public_exponent: SavedBytes(public_exponent),
            },
            Data::RsaHashed {
                name,
                modulus_length,
                public_exponent,
                hash,
            } => Self::RsaHashed {
                name,
                modulus_length,
                public_exponent: SavedBytes(public_exponent),
                hash,
            },
            Data::Ec { name, named_curve } => Self::Ec { name, named_curve },
            Data::Aes { name, length } => Self::Aes { name, length },
            Data::Hmac { name, hash, length } => Self::Hmac { name, hash, length },
            Data::Kmac { name, length } => Self::Kmac { name, length },
        }
    }
}

impl From<SavedKeyAlgorithm> for InternalAlgorithmData {
    fn from(saved: SavedKeyAlgorithm) -> Self {
        use SavedKeyAlgorithm as Saved;
        match saved {
            Saved::Key { name } => Self::Key { name },
            Saved::Rsa {
                name,
                modulus_length,
                public_exponent: SavedBytes(public_exponent),
            } => Self::Rsa {
                name,
                modulus_length,
                public_exponent,
            },
            Saved::RsaHashed {
                name,
                modulus_length,
                public_exponent: SavedBytes(public_exponent),
                hash,
            } => Self::RsaHashed {
                name,
                modulus_length,
                public_exponent,
                hash,
            },
            Saved::Ec { name, named_curve } => Self::Ec { name, named_curve },
            Saved::Aes { name, length } => Self::Aes { name, length },
            Saved::Hmac { name, hash, length } => Self::Hmac { name, hash, length },
            Saved::Kmac { name, length } => Self::Kmac { name, length },
        }
    }
}

/// Key material, which is in the file also if script may not have it: [[extractable]] is a promise to script.
#[derive(Snapshot)]
struct SavedKeyHandle {
    #[snapshot("form")]
    form: SavedKeyForm,
    #[snapshot("components")]
    components: Vec<SavedBytes>,
}

impl SavedKeyHandle {
    fn of(handle: &KeyHandle) -> Self {
        let stored = handle.to_stored();
        Self {
            form: SavedKeyForm(stored.tag),
            components: stored
                .buffers()
                .iter()
                .map(|bytes| SavedBytes(bytes.to_vec()))
                .collect(),
        }
    }

    /// The key, if there is one of these components for the algorithm.
    fn to_handle(&self, key_type: KeyType, algorithm: &InternalAlgorithmData) -> Option<KeyHandle> {
        let SavedKeyForm(form) = self.form;
        if key_type_of_form(form) != key_type || !is_form_of_keys_for(form, algorithm) {
            return None;
        }
        let components: Vec<&[u8]> = self.components.iter().map(|bytes| bytes.0.as_slice()).collect();
        let has_ec_public_key = form == HandleTag::EcPrivate && components.len() > form.buffer_count();
        KeyHandle::from_stored(
            form,
            &components,
            None,
            has_ec_public_key,
            okp_curve_from_name(algorithm.name()),
            hybrid_kem_kind_from_name(algorithm.name()),
        )
        .ok()
    }
}

fn key_type_of_form(form: HandleTag) -> KeyType {
    match form {
        HandleTag::Secret => KeyType::Secret,
        HandleTag::RsaPublic
        | HandleTag::EcPublic
        | HandleTag::MlDsaPublic
        | HandleTag::MlKemPublic
        | HandleTag::OkpPublic
        | HandleTag::HybridKemPublic => KeyType::Public,
        HandleTag::RsaPrivate
        | HandleTag::EcPrivate
        | HandleTag::MlDsaPrivate
        | HandleTag::MlKemPrivate
        | HandleTag::OkpPrivate
        | HandleTag::HybridKemPrivate => KeyType::Private,
    }
}

/// Whether the keys of the algorithm have this dictionary and material of this form.
///
/// NB: The operations on a key compare the name of its algorithm only, and rely on the rest.
fn is_form_of_keys_for(form: HandleTag, algorithm: &InternalAlgorithmData) -> bool {
    use HandleTag as Form;
    use InternalAlgorithmData as Data;
    let Utf16StringUnits::Ascii(name) = algorithm.name().as_units() else {
        return false;
    };
    let (has_its_dictionary, forms): (bool, &[Form]) = match name {
        b"AES-CBC" | b"AES-CTR" | b"AES-GCM" | b"AES-KW" | b"AES-OCB" => {
            (matches!(algorithm, Data::Aes { .. }), &[Form::Secret])
        }
        b"HMAC" => (matches!(algorithm, Data::Hmac { .. }), &[Form::Secret]),
        b"KMAC128" | b"KMAC256" => (matches!(algorithm, Data::Kmac { .. }), &[Form::Secret]),
        b"RSA-OAEP" | b"RSA-PSS" | b"RSASSA-PKCS1-v1_5" => (
            matches!(algorithm, Data::RsaHashed { .. }),
            &[Form::RsaPublic, Form::RsaPrivate],
        ),
        b"ECDH" | b"ECDSA" => (matches!(algorithm, Data::Ec { .. }), &[Form::EcPublic, Form::EcPrivate]),
        _ => (
            matches!(algorithm, Data::Key { .. }),
            match name {
                b"Argon2d" | b"Argon2i" | b"Argon2id" | b"ChaCha20-Poly1305" | b"HKDF" | b"PBKDF2" => &[Form::Secret],
                b"Ed25519" | b"Ed448" | b"X25519" | b"X448" => &[Form::OkpPublic, Form::OkpPrivate],
                b"ML-DSA-44" | b"ML-DSA-65" | b"ML-DSA-87" => &[Form::MlDsaPublic, Form::MlDsaPrivate],
                b"ML-KEM-512" | b"ML-KEM-768" | b"ML-KEM-1024" => &[Form::MlKemPublic, Form::MlKemPrivate],
                b"MLKEM768-P256" | b"MLKEM768-X25519" | b"MLKEM1024-P384" => {
                    &[Form::HybridKemPublic, Form::HybridKemPrivate]
                }
                _ => &[],
            },
        ),
    };
    has_its_dictionary && forms.contains(&form)
}

#[derive(Snapshot)]
pub(crate) struct SavedCryptoKey {
    #[snapshot("[[type]]")]
    r#type: KeyType,
    #[snapshot("[[extractable]]")]
    extractable: bool,
    #[snapshot("[[algorithm]]")]
    algorithm: SavedKeyAlgorithm,
    #[snapshot("[[algorithm_cached]]")]
    algorithm_object: Option<StoredValue>,
    #[snapshot("[[usages]]")]
    usages: Vec<KeyUsage>,
    #[snapshot("[[usages_cached]]")]
    usages_object: WorldEntries<Object>,
    #[snapshot("[[handle]]")]
    handle: SavedKeyHandle,
}

impl SavedInterface for CryptoKey {
    type Saved = SavedCryptoKey;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self {
            r#type: in_part!("SavedCryptoKey: [[type]]"),
            extractable,
            algorithm,
            key_usages,
            handle,
            cached_algorithm_objects,
            cached_usages_objects,
        } = self;
        let world = wrapper_world_of(writer.vm(), writer.realm());
        let algorithm_objects = cached_algorithm_objects.borrow();
        if algorithm_objects.iter().any(|entry| entry.world != world) {
            writer.refuse("a CryptoKey that script of another world has looked at");
        }
        let usages_object = WorldEntries::default();
        with_call_context(writer.vm(), writer.realm(), |cx| {
            usages_object.set(cx, cached_usages_objects.get(cx));
        });
        SavedCryptoKey {
            r#type: self.key_type(),
            extractable: extractable.get(),
            algorithm: algorithm.borrow().clone().into(),
            algorithm_object: algorithm_objects.first().map(|entry| entry.object),
            usages: key_usages.borrow().clone(),
            usages_object,
            handle: SavedKeyHandle::of(handle),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let (vm, realm) = (loader.vm(), loader.realm());
        let algorithm = InternalAlgorithmData::from(saved.algorithm);
        let handle = saved
            .handle
            .to_handle(saved.r#type, &algorithm)
            .ok_or_else(|| Refusal::new("this build cannot make a CryptoKey of the file"))?;
        let world = wrapper_world_of(vm, realm);
        if let Some(object) = &saved.algorithm_object
            && !object.raw_for_snapshot().is_object()
        {
            return Err(Refusal::damaged("the algorithm of a CryptoKey is not an object"));
        }
        let cached_algorithm_objects = saved
            .algorithm_object
            .map(|object| CachedAlgorithmObject { world, object });
        Ok(Self {
            r#type: Cell::new(Some(saved.r#type)),
            extractable: Cell::new(saved.extractable),
            algorithm: RefCell::new(algorithm),
            key_usages: RefCell::new(saved.usages),
            handle,
            cached_algorithm_objects: GcRefCell::new(cached_algorithm_objects.into_iter().collect()),
            cached_usages_objects: saved.usages_object,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}

/// Gives a key with an RsaHashedKeyAlgorithm the RsaKeyAlgorithm without its hash, which no operation creates, so
/// that tests can serialize one.
#[unsafe(no_mangle)]
pub extern "C" fn web_rust_crypto_key_remove_algorithm_hash_for_testing(key: &InterfaceCell) {
    let key = key.object::<CryptoKey>();
    let algorithm = match &*key.internal_algorithm() {
        InternalAlgorithmData::RsaHashed {
            name,
            modulus_length,
            public_exponent,
            ..
        } => InternalAlgorithmData::Rsa {
            name: name.clone(),
            modulus_length: *modulus_length,
            public_exponent: public_exponent.clone(),
        },
        _ => panic!("the key has an RsaHashedKeyAlgorithm"),
    };
    key.set_algorithm(algorithm);
}
