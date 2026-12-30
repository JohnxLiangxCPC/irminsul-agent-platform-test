//! Authenticated encryption of approved pairs only. The runtime supplies the
//! key independently of database access. Nonces and opaque refs are public.
use super::*;
use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

pub struct ContentKey(LessSafeKey);

fn aad(s: &Scope, run: Uuid, sources: &[Uuid]) -> Result<Aad<Vec<u8>>> {
    let bytes = serde_json::to_vec(&(
        "irminsul-memory/v1",
        &s.project.tenant,
        &s.project.project,
        &s.user,
        &s.environment,
        s.agent,
        s.version,
        s.session,
        s.generation,
        run,
        sources,
    ))
    .map_err(outage)?;
    Ok(Aad::from(bytes))
}

impl ContentKey {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(LessSafeKey::new(
            UnboundKey::new(&aead::AES_256_GCM, key).expect("32 byte key"),
        ))
    }

    pub(super) fn seal(
        &self,
        s: &Scope,
        text: &Pair,
        sources: &[Uuid],
    ) -> Result<([u8; 12], Vec<u8>)> {
        let mut nonce = [0; 12];
        SystemRandom::new().fill(&mut nonce).map_err(outage)?;
        let mut buf = serde_json::to_vec(&(&text.user, &text.answer)).map_err(outage)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                aad(s, s.run, sources)?,
                &mut buf,
            )
            .map_err(outage)?;
        Ok((nonce, buf))
    }

    pub(super) fn open(
        &self,
        s: &Scope,
        run: Uuid,
        sources: Vec<Uuid>,
        nonce: Vec<u8>,
        mut buf: Vec<u8>,
    ) -> Result<Turn> {
        let bytes = self
            .0
            .open_in_place(
                Nonce::try_assume_unique_for_key(&nonce).map_err(outage)?,
                aad(s, run, &sources)?,
                &mut buf,
            )
            .map_err(outage)?;
        let (user, answer) = serde_json::from_slice(bytes).map_err(outage)?;
        Ok(Turn {
            run,
            sources,
            text: Pair { user, answer },
        })
    }
}
