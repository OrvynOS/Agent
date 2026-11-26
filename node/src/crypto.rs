//! What a node signs, byte for byte as Orvyn's API (orvyn-core's rng and price) and the contracts
//! (OrvynRNG.sol, OrvynPriceFeed.sol) verify: BLS12-381 "min-sig" (signatures in G1, 48 bytes
//! compressed; public keys in G2, 96 bytes compressed), hashed to G1 with the POP ciphersuite.

use anyhow::{bail, Context, Result};
use blst::min_sig::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use sha3::{Digest, Keccak256};

pub const VERSION: &str = "orvyn-rng:v1";
pub const DST_SIGNATURE: &[u8] = b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";
pub const DST_POSSESSION: &[u8] = b"BLS_POP_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";

/// A node key: the secret (32 bytes, big-endian, hex) and its compressed public key (hex). The
/// same JSON the TypeScript self-host node keeps (rng-key.json), so either can use it.
#[derive(Clone, Serialize, Deserialize)]
pub struct NodeKey {
    pub secret: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
}

impl std::fmt::Debug for NodeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the secret.
        f.debug_struct("NodeKey").field("public_key", &self.public_key).finish_non_exhaustive()
    }
}

impl NodeKey {
    pub fn generate() -> NodeKey {
        let mut ikm = [0u8; 32];
        rand::fill(&mut ikm);
        let sk = SecretKey::key_gen(&ikm, &[]).expect("32 bytes of key material");
        NodeKey { secret: hex::encode(sk.to_bytes()), public_key: hex::encode(sk.sk_to_pk().compress()) }
    }

    pub fn from_secret(secret_hex: &str) -> Result<NodeKey> {
        let sk = secret(secret_hex)?;
        Ok(NodeKey { secret: hex::encode(sk.to_bytes()), public_key: hex::encode(sk.sk_to_pk().compress()) })
    }

    /// Checks the public key really is this secret's.
    pub fn check(&self) -> Result<()> {
        let derived = NodeKey::from_secret(&self.secret)?;
        if derived.public_key != self.public_key.trim_start_matches("0x").to_lowercase() {
            bail!("the key file's public key doesn't match its secret");
        }
        Ok(())
    }

    fn sk(&self) -> SecretKey {
        secret(&self.secret).expect("checked when loaded")
    }

    /// The round's contribution to Orvyn RNG.
    pub fn sign_round(&self, round: u64) -> String {
        sign(&self.sk(), &round_message(round), DST_SIGNATURE)
    }

    /// Proof that this node holds its key (sent once, when joining).
    pub fn prove_possession(&self) -> Result<String> {
        let mut m = format!("{VERSION}:pop:").into_bytes();
        m.extend(g2_eip2537(&self.public_key)?);
        Ok(sign(&self.sk(), &m, DST_POSSESSION))
    }

    /// A price observation (never slashable) or report (slashable if two differ for one round).
    pub fn sign_price(&self, kind: PriceKind, pair: &str, round: u64, price_e8: i128) -> String {
        sign(&self.sk(), &price_message(kind, pair, round, price_e8), DST_SIGNATURE)
    }
}

fn secret(secret_hex: &str) -> Result<SecretKey> {
    let bytes = hex::decode(secret_hex.trim_start_matches("0x")).context("the secret isn't hex")?;
    SecretKey::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("not a BLS12-381 secret key: {e:?}"))
}

fn sign(sk: &SecretKey, msg: &[u8], dst: &[u8]) -> String {
    hex::encode(sk.sign(msg, dst, &[]).compress())
}

pub fn round_message(round: u64) -> Vec<u8> {
    format!("{VERSION}:{round}").into_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PriceKind {
    Observation,
    Report,
}

pub fn feed_id(pair: &str) -> [u8; 32] {
    Keccak256::digest(pair.as_bytes()).into()
}

/// `abi.encodePacked(domain, keccak256(pair), uint64 round, int256 price)`.
pub fn price_message(kind: PriceKind, pair: &str, round: u64, price_e8: i128) -> Vec<u8> {
    let domain: &[u8] = match kind {
        PriceKind::Observation => b"orvyn-price-obs:v1:",
        PriceKind::Report => b"orvyn-price:v1:",
    };
    let mut m = domain.to_vec();
    m.extend(feed_id(pair));
    m.extend(round.to_be_bytes());
    // int256, two's complement, big-endian.
    let mut word = if price_e8 < 0 { [0xffu8; 32] } else { [0u8; 32] };
    word[16..].copy_from_slice(&price_e8.to_be_bytes());
    m.extend(word);
    m
}

/// A compressed G2 public key in EIP-2537 encoding (what OrvynRNG.sol takes):
/// x.c0 ‖ x.c1 ‖ y.c0 ‖ y.c1, each field element padded to 64 bytes.
pub fn g2_eip2537(public_key_hex: &str) -> Result<Vec<u8>> {
    let bytes = hex::decode(public_key_hex.trim_start_matches("0x")).context("the public key isn't hex")?;
    let pk = PublicKey::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("not a G2 public key: {e:?}"))?;
    pk.validate().map_err(|e| anyhow::anyhow!("invalid public key: {e:?}"))?;
    // Uncompressed (ZCash order): x.c1 ‖ x.c0 ‖ y.c1 ‖ y.c0, 48 bytes each.
    let raw = pk.serialize();
    let fp = |i: usize| -> Vec<u8> {
        let mut out = vec![0u8; 16];
        out.extend_from_slice(&raw[i * 48..(i + 1) * 48]);
        out
    };
    Ok([fp(1), fp(0), fp(3), fp(2)].concat())
}

/// Verify a signature (used in tests and to check before sending).
pub fn verify(sig_hex: &str, msg: &[u8], dst: &[u8], public_key_hex: &str) -> bool {
    let (Ok(sig), Ok(pk)) = (hex::decode(sig_hex), hex::decode(public_key_hex)) else { return false };
    let (Ok(sig), Ok(pk)) = (Signature::from_bytes(&sig), PublicKey::from_bytes(&pk)) else { return false };
    sig.verify(true, msg, dst, &[], &pk, true) == blst::BLST_ERROR::BLST_SUCCESS
}
