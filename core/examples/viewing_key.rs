//! Print the full viewing key a gateway needs (`ZKAS_GATEWAY_FVK`) for a wallet seed, and the
//! wallet's first invoice address, so the result can be checked against the wallet.
//!
//! The seed is read from standard input, never from the command line, so it does not land in
//! shell history or the process list:
//!
//! ```text
//! cargo run -p zkas-payment-gateway --example viewing_key -- mainnet < seed.hex
//! ```
//!
//! The viewing key cannot spend, but it reveals every payment the wallet receives: keep it as
//! private as the gateway's state file.

use std::io::Read;

use kaspa_addresses::{Address, Prefix, Version};
use orchard::keys::{FullViewingKey, Scope, SpendingKey};

fn main() {
    let network = std::env::args().nth(1).unwrap_or_else(|| "mainnet".into());
    let prefix = match network.as_str() {
        "mainnet" => Prefix::Mainnet,
        "testnet" => Prefix::Testnet,
        "simnet" => Prefix::Simnet,
        "devnet" => Prefix::Devnet,
        other => fail(&format!("network must be mainnet, testnet, simnet or devnet, not {other}")),
    };
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap_or_else(|_| fail("could not read standard input"));
    let seed: [u8; 32] = hex::decode(input.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .unwrap_or_else(|| fail("standard input must be the wallet seed: 64 hex characters"));
    // The node's own derivation (`shielded-core` `fvk_bytes_from_seed`): the seed is the Orchard
    // spending key.
    let sk = Option::<SpendingKey>::from(SpendingKey::from_bytes(seed))
        .unwrap_or_else(|| fail("that seed is not a valid Orchard spending key"));
    let fvk = FullViewingKey::from(&sk);
    let first = fvk.address_at(1u32, Scope::External).to_raw_address_bytes();
    println!("ZKAS_GATEWAY_FVK={}", hex::encode(fvk.to_bytes()));
    println!("first invoice address: {}", String::from(&Address::new(prefix, Version::ShieldedOrchard, &first)));
}

fn fail(message: &str) -> ! {
    eprintln!("viewing_key: {message}");
    std::process::exit(2)
}
