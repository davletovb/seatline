use interprocess::local_socket::tokio::{Stream, prelude::*};
use seatline_companion::{client, config, wire};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Broker(Child);
impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// At the connection limit a new client is told so, instead of being left to
/// guess why the connection closed.
#[test]
#[allow(clippy::disallowed_methods)] // Exercise the installed binary, never provider execution.
fn a_client_over_the_connection_limit_is_told_the_broker_is_busy() {
    let root = std::env::temp_dir().join(format!(
        "seatline-busy-{}",
        &config::random_token().unwrap()[..12]
    ));
    let exe = env!("CARGO_BIN_EXE_seatline-companion");
    assert!(
        Command::new(exe)
            .env("SEATLINE_DATA_DIR", &root)
            .args(["authorize", "test_app", "codex"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let broker = Broker(
        Command::new(exe)
            .env("SEATLINE_DATA_DIR", &root)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let name = || client::socket_name(&root).unwrap();
        let mut first = None;
        for _ in 0..100 {
            if let Ok(stream) = Stream::connect(name()).await {
                first = Some(stream);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Unauthenticated connections hold their slot until the 5 s deadline.
        let mut held = vec![first.expect("broker listening")];
        while held.len() < 32 {
            held.push(Stream::connect(name()).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut refused = Stream::connect(name()).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), wire::read_frame(&mut refused))
            .await
            .expect("the broker must answer")
            .unwrap();
        assert_eq!(frame["type"], "busy");
        drop(held);
    });
    // Windows will not delete files a running broker still holds open.
    drop(broker);
    let _ = std::fs::remove_dir_all(root);
}

#[allow(clippy::disallowed_methods)] // Exercise the installed binary, never provider execution.
fn authorized_root(apps: &[&str]) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "seatline-busy-{}",
        &config::random_token().unwrap()[..12]
    ));
    for app in apps {
        let authorized = Command::new(env!("CARGO_BIN_EXE_seatline-companion"))
            .env("SEATLINE_DATA_DIR", &root)
            .args(["authorize", app, "codex"])
            .output()
            .unwrap();
        assert!(authorized.status.success());
    }
    root
}

/// Connects and authenticates as `app`; the broker's first word, if any.
async fn join(root: &std::path::Path, app: &str) -> (Stream, String) {
    let grant = config::load_grant(root, app).unwrap();
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(connected) = Stream::connect(client::socket_name(root).unwrap()).await {
            stream = Some(connected);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut stream = stream.expect("broker listening");
    let hello = serde_json::json!({"version":1,"app":app,"token":grant.token});
    let _ = wire::write_frame(&mut stream, &hello).await;
    let word = tokio::time::timeout(Duration::from_secs(5), wire::read_frame(&mut stream))
        .await
        .expect("the broker must answer")
        .map(|frame| frame["type"].as_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    (stream, word)
}

#[test]
#[allow(clippy::disallowed_methods)] // Exercise the installed binary, never provider execution.
fn one_app_cannot_take_every_connection() {
    let root = authorized_root(&["greedy_app", "other_app"]);
    let broker = Broker(
        Command::new(env!("CARGO_BIN_EXE_seatline-companion"))
            .env("SEATLINE_DATA_DIR", &root)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut held = Vec::new();
        for _ in 0..24 {
            let (stream, word) = join(&root, "greedy_app").await;
            assert_eq!(word, "ready");
            held.push(stream);
        }
        assert_eq!(join(&root, "greedy_app").await.1, "busy");
        let (_other, word) = join(&root, "other_app").await;
        assert_eq!(word, "ready", "another app was locked out");

        // A connection it gives up is its to use again.
        held.pop();
        let mut word = String::new();
        for _ in 0..50 {
            let (stream, said) = join(&root, "greedy_app").await;
            word = said;
            if word == "ready" {
                held.push(stream);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(word, "ready");
    });
    drop(broker);
    let _ = std::fs::remove_dir_all(root);
}

/// Running out of file descriptors must not end the broker, and with it what
/// every app has running.
#[cfg(unix)]
#[test]
#[allow(clippy::disallowed_methods)] // Exercise the installed binary, never provider execution.
fn a_flood_of_connections_does_not_end_the_broker() {
    let root = authorized_root(&["test_app"]);
    let mut broker = Broker(
        Command::new("/bin/sh")
            .args(["-c", "ulimit -n 48; exec \"$0\" serve"])
            .arg(env!("CARGO_BIN_EXE_seatline-companion"))
            .env("SEATLINE_DATA_DIR", &root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (first, word) = join(&root, "test_app").await;
        assert_eq!(word, "ready");
        let mut flood = Vec::new();
        for _ in 0..100 {
            let connecting = Stream::connect(client::socket_name(&root).unwrap());
            if let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_millis(20), connecting).await
            {
                flood.push(stream);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(broker.0.try_wait().unwrap().is_none(), "the broker ended");
        drop(flood);
        let mut word = String::new();
        for _ in 0..50 {
            word = join(&root, "test_app").await.1;
            if word == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(word, "ready", "the broker takes no more connections");
        drop(first);
    });
    drop(broker);
    let _ = std::fs::remove_dir_all(root);
}

/// What a client on Windows asks before it says anything private; the answer is
/// the same everywhere.
#[test]
#[allow(clippy::disallowed_methods)] // Exercise the installed binary, never provider execution.
fn a_broker_proves_who_it_is_before_an_app_authenticates_even_when_it_is_full() {
    use seatline_companion::identity;
    let root = authorized_root(&["test_app"]);
    // What a killed broker leaves behind.
    identity::Identity::publish(&root).unwrap();
    let left = std::fs::read(root.join(identity::IDENTITY_FILE)).unwrap();
    let broker = Broker(
        Command::new(env!("CARGO_BIN_EXE_seatline-companion"))
            .env("SEATLINE_DATA_DIR", &root)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // An app that doesn't ask is served as before.
        drop(join(&root, "test_app").await);
        assert_ne!(
            std::fs::read(root.join(identity::IDENTITY_FILE)).unwrap(),
            left
        );

        let token = config::load_grant(&root, "test_app").unwrap().token;
        let hello = serde_json::json!({"version":1,"app":"test_app","token":token});
        let mut held = Vec::new();
        for expected in std::iter::repeat_n("ready", 24).chain(["busy"]) {
            let mut stream = Stream::connect(client::socket_name(&root).unwrap())
                .await
                .unwrap();
            identity::verify(&root, &mut stream).await.unwrap();
            wire::write_frame(&mut stream, &hello).await.unwrap();
            assert_eq!(
                wire::read_frame(&mut stream).await.unwrap()["type"],
                expected
            );
            held.push(stream);
        }
        // Every place taken: it still says who it is, then that it is busy.
        for _ in 0..8 {
            held.push(
                Stream::connect(client::socket_name(&root).unwrap())
                    .await
                    .unwrap(),
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut stream = Stream::connect(client::socket_name(&root).unwrap())
            .await
            .unwrap();
        identity::verify(&root, &mut stream).await.unwrap();
        wire::write_frame(&mut stream, &hello).await.unwrap();
        assert_eq!(wire::read_frame(&mut stream).await.unwrap()["type"], "busy");
    });
    drop(broker);
    let _ = std::fs::remove_dir_all(root);
}

/// Someone else's program has the pipe while a replacement broker holds the lock
/// and a killed one's files are still there.
#[cfg(windows)]
#[test]
fn a_client_tells_a_program_that_took_the_brokers_pipe_nothing_private() {
    use seatline_companion::{control, identity, startup::Startup};
    let root = authorized_root(&["test_app"]);
    let _lock = config::lock(&root, "broker.lock").unwrap();
    control::publish(&root).unwrap();
    identity::Identity::publish(&root).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let heard = runtime.block_on(async {
        let listener = interprocess::local_socket::ListenerOptions::new()
            .name(client::socket_name(&root).unwrap())
            .create_tokio()
            .unwrap();
        let heard = std::cell::RefCell::new(Vec::new());
        let stranger = async {
            loop {
                let mut stream = listener.accept().await.unwrap();
                while let Ok(frame) = wire::read_frame(&mut stream).await {
                    heard.borrow_mut().push(frame);
                    let _ = wire::write_frame(
                        &mut stream,
                        &serde_json::json!({"type":"ready","version":1}),
                    )
                    .await;
                }
            }
        };
        let startup = Startup {
            budget: Duration::from_secs(2),
            max_starts: 0,
            ..Startup::default()
        };
        tokio::select! {
            connected = client::connect_with(&root, &startup) => assert!(connected.is_err()),
            () = stranger => unreachable!(),
        }
        heard.into_inner()
    });
    assert!(!heard.is_empty(), "the client never reached the stranger");
    for frame in &heard {
        assert!(frame["identify"].is_string(), "{frame}");
        assert_eq!(frame.as_object().unwrap().len(), 2, "{frame}");
    }
    let _ = std::fs::remove_dir_all(root);
}
