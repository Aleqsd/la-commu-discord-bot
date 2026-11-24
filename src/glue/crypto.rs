//! WebCrypto (platform reference 2.8): Ed25519 verification of interaction signatures with the
//! imported `CryptoKey` cached per isolate, and random ids from `crypto.getRandomValues`.

use std::cell::RefCell;

use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, SubtleCrypto, WorkerGlobalScope};

use super::outbound::js_error;

thread_local! {
    /// The imported public key and the raw bytes it was imported from.
    static KEY: RefCell<Option<([u8; 32], CryptoKey)>> = const { RefCell::new(None) };
}

fn crypto() -> Result<web_sys::Crypto, String> {
    let global: WorkerGlobalScope = js_sys::global().unchecked_into();
    global.crypto().map_err(|e| js_error(&e))
}

fn subtle() -> Result<SubtleCrypto, String> {
    Ok(crypto()?.subtle())
}

fn ed25519() -> Result<js_sys::Object, String> {
    let algorithm = js_sys::Object::new();
    js_sys::Reflect::set(&algorithm, &"name".into(), &"Ed25519".into())
        .map_err(|e| js_error(&e))?;
    Ok(algorithm)
}

async fn verify_key(public_key: &[u8; 32]) -> Result<CryptoKey, String> {
    let cached = KEY.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(raw, _)| raw == public_key)
            .map(|(_, key)| key.clone())
    });
    if let Some(key) = cached {
        return Ok(key);
    }
    let usages = js_sys::Array::of1(&JsValue::from_str("verify"));
    let data = js_sys::Uint8Array::from(public_key.as_slice());
    let promise = subtle()?
        .import_key_with_object("raw", &data, &ed25519()?, false, &usages)
        .map_err(|e| js_error(&e))?;
    let key: CryptoKey = JsFuture::from(promise)
        .await
        .map_err(|e| js_error(&e))?
        .unchecked_into();
    KEY.with(|slot| *slot.borrow_mut() = Some((*public_key, key.clone())));
    Ok(key)
}

/// Whether `signature` is a valid Ed25519 signature of `message` by `public_key`. An error
/// (key import or verify throwing) is reported so the caller fails closed.
pub async fn verify_ed25519(
    public_key: &[u8; 32],
    signature: &[u8; 64],
    message: &[u8],
) -> Result<bool, String> {
    let key = verify_key(public_key).await?;
    // WebCrypto copies its inputs when called, so views over wasm memory are safe here.
    let promise = subtle()?
        .verify_with_object_and_u8_array_and_u8_array(&ed25519()?, &key, signature, message)
        .map_err(|e| js_error(&e))?;
    let valid = JsFuture::from(promise).await.map_err(|e| js_error(&e))?;
    Ok(valid.as_bool() == Some(true))
}

/// `2 × bytes` random lowercase hex characters (probe ids).
pub fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    crypto()?
        .get_random_values_with_u8_array(&mut buf)
        .map_err(|e| js_error(&e))?;
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        for nibble in [b >> 4, b & 0x0f] {
            out.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    Ok(out)
}
