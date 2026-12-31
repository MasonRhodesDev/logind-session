use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use logind_session::{resolve_session, resolve_session_with, LogindManagerProxy, MANAGER_PATH};
use zbus::{connection, fdo, interface, Connection, OwnedObjectPath};

const CALLER: u32 = 0;
const OTHER_PID: u32 = 4242;
const OWN_SESSION: &str = "test-own";
const OTHER_SESSION: &str = "test-other";
const LISTED_SESSION: &str = "test-listed";

fn session_path(id: &str) -> OwnedObjectPath {
    let name = id.replace('-', "_");
    OwnedObjectPath::try_from(format!("/org/freedesktop/login1/session/{name}")).unwrap()
}

struct FakeManager {
    session_by_pid: HashMap<u32, &'static str>,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl FakeManager {
    #[zbus(name = "GetSessionByPID")]
    fn session_by_pid(&self, pid: u32) -> fdo::Result<OwnedObjectPath> {
        self.session_by_pid
            .get(&pid)
            .map(|id| session_path(id))
            .ok_or_else(|| fdo::Error::Failed("no session for this process".into()))
    }

    #[zbus(name = "GetSession")]
    fn session(&self, _session_id: &str) -> fdo::Result<OwnedObjectPath> {
        Err(fdo::Error::Failed("no such session".into()))
    }

    #[zbus(name = "ListSessions")]
    fn sessions(&self) -> Vec<(String, u32, String, String, OwnedObjectPath)> {
        let uid = unsafe { libc::getuid() };
        vec![(
            LISTED_SESSION.into(),
            uid,
            "user".into(),
            "seat0".into(),
            session_path(LISTED_SESSION),
        )]
    }
}

struct FakeSession {
    id: &'static str,
    session_type: &'static str,
}

#[interface(name = "org.freedesktop.login1.Session")]
impl FakeSession {
    #[zbus(property, name = "Id")]
    fn id(&self) -> &str {
        self.id
    }

    #[zbus(property, name = "State")]
    fn state(&self) -> &str {
        "active"
    }

    #[zbus(property, name = "Class")]
    fn class(&self) -> &str {
        "user"
    }

    #[zbus(property, name = "Type")]
    fn session_type(&self) -> &str {
        self.session_type
    }
}

struct PrivateBus {
    daemon: Child,
    dir: PathBuf,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "logind-session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                dir.join("bus").display()
            ),
        )
        .unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("these tests need dbus-daemon on PATH");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            daemon,
            dir,
            address: address.trim().to_owned(),
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct FakeLogind {
    client: Connection,
    _service: Connection,
    _bus: PrivateBus,
}

impl FakeLogind {
    async fn start(session_by_pid: HashMap<u32, &'static str>) -> Self {
        let bus = PrivateBus::start();
        let mut service = connection::Builder::address(bus.address.as_str())
            .name("org.freedesktop.login1")
            .serve_at(MANAGER_PATH, FakeManager { session_by_pid });
        for (id, session_type) in [
            (OWN_SESSION, "tty"),
            (OTHER_SESSION, "tty"),
            (LISTED_SESSION, "wayland"),
        ] {
            service = service.serve_at(session_path(id), FakeSession { id, session_type });
        }
        let service = service.build().await.unwrap();
        let client = connection::Builder::address(bus.address.as_str())
            .build()
            .await
            .unwrap();
        Self {
            client,
            _service: service,
            _bus: bus,
        }
    }
}

#[tokio::test]
async fn manager_proxy_looks_up_a_session_by_pid() {
    let logind = FakeLogind::start(HashMap::from([(CALLER, OWN_SESSION)])).await;
    let manager = LogindManagerProxy::new(&logind.client).await.unwrap();

    let path = manager.get_session_by_pid(CALLER).await.unwrap();

    assert_eq!(path, session_path(OWN_SESSION));
}

#[tokio::test]
async fn own_session_wins_over_a_higher_scored_listed_session() {
    let logind = FakeLogind::start(HashMap::from([(CALLER, OWN_SESSION)])).await;

    let session = resolve_session(&logind.client).await.unwrap();

    assert_eq!(session.id(), OWN_SESSION);
    assert_eq!(session.path(), &session_path(OWN_SESSION));
}

#[tokio::test]
async fn given_pid_selects_the_session_of_that_process() {
    let logind = FakeLogind::start(HashMap::from([
        (CALLER, OWN_SESSION),
        (OTHER_PID, OTHER_SESSION),
    ]))
    .await;
    let manager = LogindManagerProxy::new(&logind.client).await.unwrap();

    let session = resolve_session_with(&logind.client, &manager, OTHER_PID)
        .await
        .unwrap();

    assert_eq!(session.id(), OTHER_SESSION);
}

#[tokio::test]
async fn process_outside_any_session_falls_back_to_the_listed_session() {
    let logind = FakeLogind::start(HashMap::new()).await;

    let session = resolve_session(&logind.client).await.unwrap();

    assert_eq!(session.id(), LISTED_SESSION);
}
