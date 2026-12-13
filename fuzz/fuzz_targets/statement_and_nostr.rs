#![no_main]

use dlctix::musig2::secp256k1::{Keypair, Secp256k1, SecretKey};
use libfuzzer_sys::fuzz_target;
use oracle::publication::{Record, parse_event};
use oracle::statement::SignedStatement;
use oracle::{AddEventEntries, CreateEvent};

fuzz_target!(|data: &[u8]| {
    if let Ok(signed) = serde_json::from_slice::<SignedStatement>(data) {
        let _ = signed.statement.digest();
        let secp = Secp256k1::new();
        let kp = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([7u8; 32]).unwrap());
        let (xonly, _) = kp.x_only_public_key();
        let _ = signed.verify(&xonly);
    }
    let _ = serde_json::from_slice::<CreateEvent>(data);
    let _ = serde_json::from_slice::<AddEventEntries>(data);
    if let Ok(event) = serde_json::from_slice::<nostr::event::Event>(data)
        && let Ok(record) = parse_event(&event)
    {
        let _ = record.verify();
    }
    if let Ok(record) = serde_json::from_slice::<Record>(data) {
        let _ = record.verify();
    }
});
