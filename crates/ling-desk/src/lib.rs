//! LingDesk: a small remote desktop in the manner of RustDesk.
//!
//! * [`keys`] -- a device's ML-DSA-87 login key, its 12-digit id (an HTMT hash
//!   of the public key) and the sealed key file;
//! * [`proto`] -- the handshake and the encrypted records;
//! * [`engine`] -- hosting, viewing, approvals, trusted devices, over an [`engine::Io`]
//!   the platform supplies (sockets, screen, input, files). Never blocks on I/O;
//! * [`api`] -- the `desk_*` builtins, shared by the desktop runtime and the LingOS kernel;
//! * `host` (feature `std`) -- the [`engine::Io`] for desktop systems and its thread.
//!
//! HTMT (hypertoroidal Moebius-tetrahedral) is `ling_crypto::hypertorus`. It is an
//! original, unreviewed function, so nothing rests on it alone: the key file runs
//! Argon2id first, and signatures / key exchange are the FIPS algorithms.
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;

pub mod api;
pub mod engine;
#[cfg(feature = "std")]
pub mod host;
pub mod keys;
pub mod proto;
