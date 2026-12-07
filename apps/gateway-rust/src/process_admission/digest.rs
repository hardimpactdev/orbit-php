//! Process runtime digests shared with PHP's ProcessRuntimeDigest.
use hmac::{Hmac, KeyInit as _, Mac as _};
use laravel::crypt::Encrypter;
use sha2::Sha256;

pub(crate) fn spec(json: &[u8]) -> laravel::Result<String> {
    Ok(SpecKey::load()?.sign(json))
}

pub(crate) fn environment_path(id: i64, content: &[u8]) -> laravel::Result<String> {
    let key = subkey(b"orbit:process:environment-file:v1")?;
    let digest = hex::encode(mac(&key, content));
    Ok(format!("/etc/orbit/processes/{id}/{digest}.env"))
}

pub(crate) struct SpecKey([u8; 32]);

impl SpecKey {
    pub(crate) fn load() -> laravel::Result<Self> {
        Ok(Self(subkey(b"orbit:process:docker-spec:v1")?))
    }

    pub(crate) fn sign(&self, json: &[u8]) -> String {
        hex::encode(mac(&self.0, json))
    }

    pub(crate) fn legacy_label(&self, label: &str) -> String {
        let key = mac(&self.0, b"legacy-label");
        hex::encode(mac(&key, label.as_bytes()))
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self(mac(&[0; 32], b"orbit:process:docker-spec:v1"))
    }
}

fn subkey(context: &[u8]) -> laravel::Result<[u8; 32]> {
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    Ok(mac(encrypter.key(), context))
}

fn mac(key: &[u8], content: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(content);
    mac.finalize().into_bytes().into()
}
