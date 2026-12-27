// SQLCipher's crypto, from the RustCrypto crates, so the app needs no OpenSSL on any system. SQLCipher calls
// monk_cipher_setup because src-tauri/.cargo/config.toml names it in LIBSQLITE3_FLAGS. AES-256-CBC, HMAC and PBKDF2 as
// SQLCipher 4 defines them, so a database the phone made opens here and the other way round.
use std::ffi::{c_char, c_int, c_void};
use std::slice::{from_raw_parts, from_raw_parts_mut};

use aes::Aes256;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, generic_array::GenericArray};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha1::Sha1;
use sha2::{Sha256, Sha512};

const OK: c_int = 0;
const ERROR: c_int = 1;
type Ctx = *mut c_void;

// The same order as struct sqlcipher_provider in sqlcipher.c 4.21. `next` belongs to SQLCipher and comes after these.
#[repr(C)]
pub struct Provider {
    init: Option<extern "C" fn() -> c_int>,
    shutdown: Option<extern "C" fn()>,
    provider_name: extern "C" fn(Ctx) -> *const c_char,
    add_random: extern "C" fn(Ctx, *const c_void, c_int) -> c_int,
    random: unsafe extern "C" fn(Ctx, *mut c_void, c_int) -> c_int,
    hmac: unsafe extern "C" fn(Ctx, c_int, *const u8, c_int, *const u8, c_int, *const u8, c_int, *mut u8) -> c_int,
    kdf: unsafe extern "C" fn(Ctx, c_int, *const u8, c_int, *const u8, c_int, c_int, c_int, *mut u8) -> c_int,
    cipher: unsafe extern "C" fn(Ctx, c_int, *const u8, c_int, *const u8, *const u8, c_int, *mut u8) -> c_int,
    cipher_name: extern "C" fn(Ctx) -> *const c_char,
    key_sz: extern "C" fn(Ctx) -> c_int,
    iv_sz: extern "C" fn(Ctx) -> c_int,
    block_sz: extern "C" fn(Ctx) -> c_int,
    hmac_sz: extern "C" fn(Ctx, c_int) -> c_int,
    ctx_init: extern "C" fn(*mut Ctx) -> c_int,
    ctx_free: extern "C" fn(*mut Ctx) -> c_int,
    fips_status: extern "C" fn(Ctx) -> c_int,
    provider_version: extern "C" fn(Ctx) -> *const c_char,
}

extern "C" fn provider_name(_: Ctx) -> *const c_char { c"rustcrypto".as_ptr() }
extern "C" fn provider_version(_: Ctx) -> *const c_char { c"1".as_ptr() }
extern "C" fn cipher_name(_: Ctx) -> *const c_char { c"aes-256-cbc".as_ptr() }
extern "C" fn add_random(_: Ctx, _: *const c_void, _: c_int) -> c_int { OK }
extern "C" fn key_sz(_: Ctx) -> c_int { 32 }
extern "C" fn sixteen(_: Ctx) -> c_int { 16 }
extern "C" fn ctx_nothing(_: *mut Ctx) -> c_int { OK }
extern "C" fn no_fips(_: Ctx) -> c_int { 0 }
extern "C" fn hmac_sz(_: Ctx, alg: c_int) -> c_int { [20, 32, 64].get(alg as usize).copied().unwrap_or(0) }

unsafe fn bytes<'a>(p: *const u8, n: c_int) -> &'a [u8] {
    if p.is_null() || n <= 0 { &[] } else { unsafe { from_raw_parts(p, n as usize) } }
}

unsafe extern "C" fn random(_: Ctx, out: *mut c_void, n: c_int) -> c_int {
    if n < 0 || out.is_null() { return ERROR; }
    let out = unsafe { from_raw_parts_mut(out as *mut u8, n as usize) };
    if rand::rngs::OsRng.try_fill_bytes(out).is_ok() { OK } else { ERROR }
}

fn mac<M: Mac + hmac::digest::KeyInit>(key: &[u8], parts: &[&[u8]], out: &mut [u8]) -> bool {
    let Ok(mut m) = <M as hmac::digest::KeyInit>::new_from_slice(key) else { return false };
    parts.iter().for_each(|p| m.update(p));
    out.copy_from_slice(&m.finalize().into_bytes());
    true
}

unsafe extern "C" fn hmac_of(_: Ctx, alg: c_int, key: *const u8, key_n: c_int, a: *const u8, a_n: c_int, b: *const u8, b_n: c_int, out: *mut u8) -> c_int {
    let n = [20, 32, 64].get(alg as usize).copied().unwrap_or(0);
    if a.is_null() || out.is_null() || n == 0 { return ERROR; }
    let (key, parts, out) = unsafe { (bytes(key, key_n), [bytes(a, a_n), bytes(b, b_n)], from_raw_parts_mut(out, n)) };
    let done = match alg {
        0 => mac::<Hmac<Sha1>>(key, &parts, out),
        1 => mac::<Hmac<Sha256>>(key, &parts, out),
        _ => mac::<Hmac<Sha512>>(key, &parts, out),
    };
    if done { OK } else { ERROR }
}

unsafe extern "C" fn kdf(_: Ctx, alg: c_int, pass: *const u8, pass_n: c_int, salt: *const u8, salt_n: c_int, rounds: c_int, key_n: c_int, key: *mut u8) -> c_int {
    if key.is_null() || key_n <= 0 || rounds <= 0 { return ERROR; }
    let (pass, salt, out) = unsafe { (bytes(pass, pass_n), bytes(salt, salt_n), from_raw_parts_mut(key, key_n as usize)) };
    let done = match alg {
        0 => pbkdf2::pbkdf2::<Hmac<Sha1>>(pass, salt, rounds as u32, out),
        1 => pbkdf2::pbkdf2::<Hmac<Sha256>>(pass, salt, rounds as u32, out),
        2 => pbkdf2::pbkdf2::<Hmac<Sha512>>(pass, salt, rounds as u32, out),
        _ => return ERROR,
    };
    if done.is_ok() { OK } else { ERROR }
}

unsafe extern "C" fn cipher(_: Ctx, mode: c_int, key: *const u8, key_n: c_int, iv: *const u8, input: *const u8, n: c_int, out: *mut u8) -> c_int {
    if key_n != 32 || n < 0 || n % 16 != 0 || key.is_null() || iv.is_null() || input.is_null() || out.is_null() { return ERROR; }
    // SQLCipher may pass the same memory as input and output, so it is copied first and worked on in place.
    unsafe { std::ptr::copy(input, out, n as usize) };
    let (key, iv, out) = unsafe { (from_raw_parts(key, 32), from_raw_parts(iv, 16), from_raw_parts_mut(out, n as usize)) };
    let (key, iv) = (GenericArray::from_slice(key), GenericArray::from_slice(iv));
    if mode == 1 {
        let mut c = cbc::Encryptor::<Aes256>::new(key, iv);
        out.chunks_exact_mut(16).for_each(|b| c.encrypt_block_mut(GenericArray::from_mut_slice(b)));
    } else {
        let mut c = cbc::Decryptor::<Aes256>::new(key, iv);
        out.chunks_exact_mut(16).for_each(|b| c.decrypt_block_mut(GenericArray::from_mut_slice(b)));
    }
    OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn monk_cipher_setup(p: *mut Provider) -> c_int {
    unsafe {
        p.write(Provider {
            init: None, shutdown: None, provider_name, add_random, random, hmac: hmac_of, kdf, cipher, cipher_name, key_sz,
            iv_sz: sixteen, block_sz: sixteen, hmac_sz, ctx_init: ctx_nothing, ctx_free: ctx_nothing, fips_status: no_fips, provider_version,
        })
    };
    OK
}
