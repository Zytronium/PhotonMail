use std::io::Cursor;

use base64::{Engine, engine::general_purpose::STANDARD};
use mail_parser::{MessageParser, MimeHeaders, PartType};
use pgp::{
    composed::{Deserializable, Message, SignedSecretKey},
    types::Password,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const KEYRING_ID_PREFIX: &str = "openpgp:";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct KeyInfo {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize, Serialize)]
struct StoredSecret {
    private_key: String,
    passphrase: String,
}

pub fn import_key(bytes: &[u8], passphrase: &str, name: String) -> Result<KeyInfo, String> {
    let (key, _) = SignedSecretKey::from_reader_single(Cursor::new(bytes))
        .map_err(|error| format!("This file is not a supported OpenPGP private key: {error}"))?;
    let digest = Sha256::digest(bytes);
    let id = format!(
        "pgp-{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let key_info = KeyInfo { id, name };
    let stored = StoredSecret {
        private_key: STANDARD.encode(bytes),
        passphrase: passphrase.to_string(),
    };
    let stored = serde_json::to_string(&stored).map_err(|error| error.to_string())?;
    crate::mail::config::save_password(&keyring_id(&key_info.id), &stored)
        .map_err(|error| format!("Couldn't save this OpenPGP key to the OS keyring: {error}"))?;
    drop(key);
    Ok(key_info)
}

pub fn remove_key(id: &str) -> Result<(), String> {
    crate::mail::config::delete_password(&keyring_id(id))
        .map_err(|error| format!("Couldn't remove this OpenPGP key from the OS keyring: {error}"))
}

pub fn decrypt_mime_body(raw: &[u8], keys: &[KeyInfo]) -> Result<Option<Vec<u8>>, String> {
    let Some(ciphertext) = encrypted_payload(raw) else {
        return Ok(None);
    };

    if keys.is_empty() {
        return Err(
            "This message is OpenPGP-encrypted. Import your private key in Settings to read it."
                .to_string(),
        );
    }

    for key_info in keys {
        let Some(stored) = load_secret(key_info)? else {
            continue;
        };
        let bytes = STANDARD
            .decode(stored.private_key)
            .map_err(|error| format!("The saved OpenPGP key is damaged: {error}"))?;
        let (key, _) = SignedSecretKey::from_reader_single(Cursor::new(bytes))
            .map_err(|error| format!("The saved OpenPGP key could not be read: {error}"))?;
        let password: Password = stored.passphrase.into();
        let result = decrypt_message(&ciphertext, &password, &key);
        if let Ok(plaintext) = result {
            return Ok(Some(plaintext));
        }
    }

    Err("None of the imported OpenPGP keys could decrypt this message.".to_string())
}

fn load_secret(key: &KeyInfo) -> Result<Option<StoredSecret>, String> {
    match crate::mail::config::load_password(&keyring_id(&key.id)) {
        Ok(secret) => serde_json::from_str(&secret)
            .map(Some)
            .map_err(|error| format!("The saved OpenPGP key could not be read: {error}")),
        Err(_) => Ok(None),
    }
}

fn keyring_id(id: &str) -> String {
    format!("{KEYRING_ID_PREFIX}{id}")
}

fn decrypt_message(
    ciphertext: &[u8],
    password: &Password,
    key: &SignedSecretKey,
) -> Result<Vec<u8>, String> {
    let message = if ciphertext.starts_with(b"-----BEGIN PGP MESSAGE-----") {
        Message::from_armor(Cursor::new(ciphertext)).map(|(message, _)| message)
    } else {
        Message::from_bytes(Cursor::new(ciphertext))
    }
    .map_err(|error| format!("The encrypted message could not be parsed: {error}"))?;
    let message = message
        .decrypt(password, key)
        .map_err(|_| "the key or passphrase did not match".to_string())?;
    let mut message = message
        .decompress()
        .map_err(|error| format!("The decrypted message could not be decompressed: {error}"))?;
    message
        .as_data_vec()
        .map_err(|error| format!("The decrypted message could not be read: {error}"))
}

fn encrypted_payload(raw: &[u8]) -> Option<Vec<u8>> {
    let message = MessageParser::default().parse(raw)?;
    let root = message.root_part();
    let content_type = root.content_type()?;
    if !content_type.c_type.eq_ignore_ascii_case("multipart")
        || !content_type
            .c_subtype
            .as_deref()
            .is_some_and(|subtype| subtype.eq_ignore_ascii_case("encrypted"))
    {
        return inline_payload(&message);
    }

    let PartType::Multipart(children) = &root.body else {
        return None;
    };
    let mut parts = children.iter();
    let control = message.part(*parts.next()?)?;
    let control_type = control.content_type()?;
    if !control_type.c_type.eq_ignore_ascii_case("application")
        || !control_type
            .c_subtype
            .as_deref()
            .is_some_and(|subtype| subtype.eq_ignore_ascii_case("pgp-encrypted"))
    {
        return None;
    }
    let encrypted = message.part(*parts.next()?)?;
    match &encrypted.body {
        PartType::Binary(bytes) | PartType::InlineBinary(bytes) => Some(bytes.to_vec()),
        PartType::Text(text) => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}

fn inline_payload(message: &mail_parser::Message<'_>) -> Option<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN PGP MESSAGE-----";
    const END: &str = "-----END PGP MESSAGE-----";

    let body = message.body_text(0)?;
    let start = body.find(BEGIN)?;
    let end = body[start..].find(END)? + start + END.len();
    Some(body[start..end].as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::{decrypt_message, decrypt_mime_body, encrypted_payload};
    use pgp::{
        composed::{EncryptionCaps, KeyType, MessageBuilder, SecretKeyParamsBuilder},
        crypto::sym::SymmetricKeyAlgorithm,
        types::{CompressionAlgorithm, Password},
    };
    use rand_08::{SeedableRng, rngs::StdRng};

    const MIME_ENCRYPTED: &[u8] = b"From: sender@example.test\r\nContent-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"pgp-boundary\"\r\n\r\n--pgp-boundary\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--pgp-boundary\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\nAQID\r\n--pgp-boundary--\r\n";

    #[test]
    fn extracts_binary_payload_from_pgp_mime() {
        assert_eq!(encrypted_payload(MIME_ENCRYPTED), Some(vec![1, 2, 3]));
    }

    #[test]
    fn extracts_armored_inline_payload() {
        let raw = b"Content-Type: text/plain; charset=utf-8\r\n\r\nBefore\r\n-----BEGIN PGP MESSAGE-----\r\nYWJj\r\n-----END PGP MESSAGE-----\r\nAfter";

        assert_eq!(
            encrypted_payload(raw),
            Some(b"-----BEGIN PGP MESSAGE-----\r\nYWJj\r\n-----END PGP MESSAGE-----".to_vec())
        );
    }

    #[test]
    fn encrypted_message_without_keys_requests_key_import() {
        let error = decrypt_mime_body(MIME_ENCRYPTED, &[]).unwrap_err();

        assert!(error.contains("Import your private key"));
    }

    #[test]
    fn ordinary_mail_is_not_treated_as_openpgp() {
        let raw = b"Content-Type: text/plain\r\n\r\nOrdinary message";

        assert_eq!(encrypted_payload(raw), None);
    }

    #[test]
    fn decrypts_armored_and_binary_openpgp_messages() {
        let passphrase = "test passphrase".to_string();
        let params = SecretKeyParamsBuilder::default()
            .key_type(KeyType::Rsa(2048))
            .can_certify(true)
            .can_sign(true)
            .can_encrypt(EncryptionCaps::All)
            .passphrase(Some(passphrase.clone()))
            .primary_user_id("Test User <test@example.test>".to_string())
            .build()
            .unwrap();
        let mut key_rng = StdRng::seed_from_u64(1);
        let secret_key = params.generate(&mut key_rng).unwrap();
        let public_key = secret_key.public_key();
        let mut encryption_rng = StdRng::seed_from_u64(2);
        let plaintext = "Content-Type: text/plain\r\n\r\nprivate mail body";
        let mut builder = MessageBuilder::from_bytes("message.eml", plaintext);
        builder.compression(CompressionAlgorithm::ZLIB);
        let mut builder = builder.seipd_v1(&mut encryption_rng, SymmetricKeyAlgorithm::AES128);
        builder
            .encrypt_to_key(&mut encryption_rng, &public_key)
            .unwrap();
        let encrypted = builder
            .to_armored_string(&mut encryption_rng, Default::default())
            .unwrap();
        let password: Password = passphrase.into();
        let decrypted = decrypt_message(encrypted.as_bytes(), &password, &secret_key).unwrap();

        assert_eq!(decrypted, plaintext.as_bytes());

        let mut binary_rng = StdRng::seed_from_u64(3);
        let mut builder = MessageBuilder::from_bytes("message.eml", plaintext);
        builder.compression(CompressionAlgorithm::ZLIB);
        let mut builder = builder.seipd_v1(&mut binary_rng, SymmetricKeyAlgorithm::AES128);
        builder
            .encrypt_to_key(&mut binary_rng, &secret_key.public_key())
            .unwrap();
        let encrypted = builder.to_vec(&mut binary_rng).unwrap();
        let decrypted = decrypt_message(&encrypted, &password, &secret_key).unwrap();
        assert_eq!(decrypted, plaintext.as_bytes());

        let wrong_password: Password = "incorrect passphrase".to_string().into();
        assert!(decrypt_message(&encrypted, &wrong_password, &secret_key).is_err());
    }
}
