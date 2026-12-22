//! How a client can tell this user's broker from someone else's program.
//!
//! On Windows anyone on the computer can create a pipe of any name that is free,
//! so while no broker listens another user's program could take its place and be
//! sent app tokens and prompts. Nothing on disk can rule that out: whatever says
//! that a broker is running was written before or after the pipe was made. So the
//! one that answers has to prove itself first:
//!
//! - A broker makes a random secret when it starts and keeps it in
//!   `broker-identity`, which only this user can read. It is never sent.
//! - The client sends `{"version":1,"identify":NONCE}` with a random nonce, and the
//!   broker answers `{"type":"identity","proof":…}`: the HMAC-SHA-256 of the
//!   nonce under the secret. Only then does the client authenticate.
//!
//! A secret left by a broker that was killed proves nothing for anyone else,
//! since nobody else can read it. On Unix the socket is in a directory only this
//! user can enter, so clients there don't ask.
use std::io;
use std::path::Path;
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{PROTOCOL_VERSION, config, wire};

/// Holds the running broker's secret, readable by the current user only.
pub const IDENTITY_FILE: &str = "broker-identity";
/// How long a client waits for the proof.
const PATIENCE: Duration = Duration::from_secs(5);

/// The broker's side: its secret.
pub struct Identity(String);

impl Identity {
    /// Makes a new secret and stores it. Before the broker listens, so that a
    /// client that reaches it always finds the secret it answers with.
    pub fn publish(root: &Path) -> io::Result<Self> {
        let secret = config::random_token()?;
        config::write_private(&root.join(IDENTITY_FILE), secret.as_bytes())?;
        Ok(Self(secret))
    }

    /// The answer to `frame`, if it asks who this is.
    pub fn answer(&self, frame: &Value) -> Option<Value> {
        let nonce = frame["identify"].as_str().filter(|nonce| valid(nonce))?;
        (frame["version"] == PROTOCOL_VERSION)
            .then(|| json!({"type":"identity","proof":proof(&self.0, nonce)}))
    }
}

/// Removes the stored secret of a broker that is leaving.
pub fn withdraw(root: &Path) {
    let _ = std::fs::remove_file(root.join(IDENTITY_FILE));
}

/// Makes whatever is at the other end of `stream` prove that it is this user's
/// broker. Until this returns, `stream` must carry nothing private.
pub async fn verify<S: AsyncRead + AsyncWrite + Unpin>(
    root: &Path,
    stream: &mut S,
) -> io::Result<()> {
    let nonce = config::random_token()?;
    let ask = json!({"version":PROTOCOL_VERSION,"identify":nonce});
    let answer = tokio::time::timeout(PATIENCE, async {
        wire::write_frame(stream, &ask).await?;
        wire::read_frame(stream).await
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| refused())?;
    // Read after the answer: a broker that has just started has replaced it.
    let secret = std::fs::read_to_string(root.join(IDENTITY_FILE)).map_err(|_| refused())?;
    let secret = secret.trim();
    let given = answer["proof"].as_str().unwrap_or("");
    if valid(secret) && config::same_token(&proof(secret, &nonce), given) {
        Ok(())
    } else {
        Err(refused())
    }
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionRefused,
        "what answered did not prove to be this user's Seatline",
    )
}

/// A random token: 64 hexadecimal digits.
fn valid(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn proof(secret: &str, nonce: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(b"seatline broker identity 1:");
    mac.update(nonce.as_bytes());
    let bytes = mac.finalize().into_bytes();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "seatline-identity-{}",
            &config::random_token().unwrap()[..12]
        ))
    }

    /// Verifies against a peer that answers the first frame with `answer`.
    async fn verified(root: &Path, answer: impl FnOnce(&Value) -> Option<Value>) -> bool {
        let (mut client, mut peer) = tokio::io::duplex(4096);
        let peer = async {
            let frame = wire::read_frame(&mut peer).await.unwrap();
            if let Some(answer) = answer(&frame) {
                wire::write_frame(&mut peer, &answer).await.unwrap();
            }
            drop(peer);
        };
        tokio::join!(verify(root, &mut client), peer).0.is_ok()
    }

    #[tokio::test]
    async fn only_the_holder_of_the_stored_secret_is_taken_for_the_broker() {
        let root = root();
        let broker = Identity::publish(&root).unwrap();
        assert!(verified(&root, |frame| broker.answer(frame)).await);

        // A replacement broker holds the lock but does not listen yet, a killed
        // broker's files are still there, and someone else has the pipe.
        let _lock = config::lock(&root, "broker.lock").unwrap();
        crate::control::publish(&root).unwrap();
        let stranger = Identity(config::random_token().unwrap());
        assert!(!verified(&root, |frame| stranger.answer(frame)).await);
        for guess in [
            json!({"type":"ready","version":1}),
            json!({"type":"identity"}),
            json!({"type":"identity","proof":""}),
        ] {
            assert!(!verified(&root, |_| Some(guess)).await);
        }
        assert!(!verified(&root, |_| None).await);
        // An earlier answer is no use for a new question.
        let old = broker.answer(&json!({"version":1,"identify":"a".repeat(64)}));
        assert!(!verified(&root, |_| old).await);

        withdraw(&root);
        assert!(!verified(&root, |frame| broker.answer(frame)).await);
        // An empty file is no secret at all.
        std::fs::write(root.join(IDENTITY_FILE), "").unwrap();
        let nobody = Identity(String::new());
        assert!(!verified(&root, |frame| nobody.answer(frame)).await);
        let _ = std::fs::remove_dir_all(root);
    }
}
