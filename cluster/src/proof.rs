use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::Interceptor;

use crate::configuration::NodeKey;

const METADATA: &str = "authorization";

#[derive(Clone, Debug, Default)]
pub struct NodeProof(Option<MetadataValue<Ascii>>);

impl NodeProof {
    pub fn new(key: Option<&NodeKey>) -> Self {
        Self(key.and_then(|key| format!("Bearer {}", key.expose()).parse().ok()))
    }

    pub fn carry(&self) -> Carry {
        Carry(self.0.clone())
    }

    pub fn check(&self) -> Check {
        Check(self.0.clone())
    }
}

#[derive(Clone, Debug)]
pub struct Carry(Option<MetadataValue<Ascii>>);

impl Interceptor for Carry {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(proof) = &self.0 {
            request.metadata_mut().insert(METADATA, proof.clone());
        }
        Ok(request)
    }
}

#[derive(Clone, Debug)]
pub struct Check(Option<MetadataValue<Ascii>>);

impl Interceptor for Check {
    fn call(&mut self, request: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        match &self.0 {
            Some(expected) if request.metadata().get(METADATA) != Some(expected) => Err(
                tonic::Status::permission_denied("the call does not carry the cluster's node key"),
            ),
            _ => Ok(request),
        }
    }
}

/// The key of the two workers that run `machine` together, for the one start
/// that `nonce` is of. Both make it, so that it is never sent.
pub fn key_of_two(key: &NodeKey, machine: &str, nonce: &[u8]) -> [u8; 32] {
    let mut made = [0; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(b"virtax straddle"), key.expose().as_bytes())
        .expand_multi_info(
            &[&nonce.len().to_le_bytes(), nonce, machine.as_bytes()],
            &mut made,
        )
        .expect("32 bytes is a length HKDF-SHA256 can give");
    made
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> NodeKey {
        toml::Value::String(text.to_owned()).try_into().unwrap()
    }

    #[test]
    fn two_workers_make_the_same_key_and_no_other_start_or_machine_has_it() {
        let made = key_of_two(&key("node"), "mch_a", &[1; 16]);
        assert_eq!(made, key_of_two(&key("node"), "mch_a", &[1; 16]));
        for other in [
            key_of_two(&key("other"), "mch_a", &[1; 16]),
            key_of_two(&key("node"), "mch_b", &[1; 16]),
            key_of_two(&key("node"), "mch_a", &[2; 16]),
        ] {
            assert_ne!(made, other);
        }
    }

    #[test]
    fn a_call_carrying_the_key_passes_and_one_without_it_is_refused() {
        let proof = NodeProof::new(Some(&key("node")));
        let carried = proof.carry().call(tonic::Request::new(())).unwrap();
        assert!(proof.check().call(carried).is_ok());
        let other = NodeProof::new(Some(&key("other")))
            .carry()
            .call(tonic::Request::new(()))
            .unwrap();
        assert_eq!(
            proof.check().call(other).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(proof.check().call(tonic::Request::new(())).is_err());
    }
}
