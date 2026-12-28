//! Desktop and CLI daemon elect a single owner per data root. The secondary
//! forwards one command per connection and never replays ambiguous mutations.
use super::*;
use management::Manager;
use openbitfun_services_core::json_store::JsonFileStore;
use serde_json::Value;
use std::{fs::File, net::Ipv4Addr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};
use uuid::Uuid;

type Response = std::result::Result<Value, String>;
struct Owner {
    stop: CancellationToken,
    job: tokio::task::JoinHandle<()>,
    manager: Arc<Manager>,
    _lock: File,
}
static OWNER: Mutex<Option<Owner>> = Mutex::const_new(None);
static WATCH: std::sync::Mutex<Option<CancellationToken>> = std::sync::Mutex::new(None);

pub(super) fn root() -> Result<PathBuf> {
    Ok(openbitfun_core::infrastructure::try_get_path_manager_arc()?
        .user_data_dir()
        .join("device-superagents"))
}
async fn frame(stream: &mut TcpStream, limit: usize) -> Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    ensure!(len <= limit, "oversize local request");
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}
async fn send(stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(bytes).await?;
    Ok(())
}
async fn serve(stream: &mut TcpStream, manager: Arc<Manager>, secret: Uuid) -> Result<()> {
    let req = tokio::time::timeout(Duration::from_secs(5), async {
        let mut key = [0; 16];
        stream.read_exact(&mut key).await?;
        ensure!(key == *secret.as_bytes(), "invalid local credentials");
        Ok::<DeviceSuperAgentRequest, anyhow::Error>(serde_json::from_slice(
            &frame(stream, 1024 * 1024).await?,
        )?)
    })
    .await??;
    let result = manager.handle(req).await.map_err(|e| format!("{e:#}"));
    tokio::time::timeout(
        Duration::from_secs(5),
        send(stream, &serde_json::to_vec(&result)?),
    )
    .await?
}
async fn elect(dir: &Path) -> Result<Option<Arc<Manager>>> {
    let mut current = OWNER.lock().await;
    if let Some(owner) = &*current {
        return Ok(Some(owner.manager.clone()));
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            std::fs::symlink_metadata(dir)?.is_dir()
                && dir.metadata()?.permissions().mode() & 0o077 == 0,
            "private owner directory required"
        );
    }
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("owner.lock"))?;
    if let Err(e) = fs2::FileExt::try_lock_exclusive(&lock) {
        if e.kind() == std::io::ErrorKind::WouldBlock
            || e.raw_os_error() == fs2::lock_contended_error().raw_os_error()
        {
            return Ok(None);
        }
        return Err(e.into());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let secret = Uuid::new_v4();
    JsonFileStore
        .write_atomic_strict(
            &dir.join("endpoint.json"),
            &(listener.local_addr()?.port(), secret),
        )
        .await?;
    let manager = Arc::new(Manager::restore(dir.to_owned()).await?);
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let state = manager.clone();
    let job = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = signal.cancelled() => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                addr = listener.accept(), if connections.len() < 32 => {
                    if let Ok((mut stream, _)) = addr {
                        let manager = state.clone();
                        connections.spawn(async move {
                            let _ = serve(&mut stream, manager, secret).await;
                        });
                    }
                }
            }
        }
        while connections.join_next().await.is_some() {}
    });
    *current = Some(Owner {
        manager: manager.clone(),
        stop,
        job,
        _lock: lock,
    });
    Ok(Some(manager))
}
async fn route(r: DeviceSuperAgentRequest) -> Result<Value> {
    let dir = root()?;
    if let Some(manager) = elect(&dir).await? {
        return manager.handle(r).await;
    }
    let (port, secret): (u16, Uuid) = JsonFileStore
        .read_optional(&dir.join("endpoint.json"))
        .await?
        .context("owner starting")?;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    stream.write_all(secret.as_bytes()).await?;
    send(&mut stream, &serde_json::to_vec(&r)?).await?;
    let bytes = tokio::time::timeout(
        Duration::from_secs(240),
        frame(&mut stream, 16 * 1024 * 1024),
    )
    .await
    .context("owner response timed out, check state before retrying")??;
    let response: Response = serde_json::from_slice(&bytes)?;
    let mut value = response.map_err(anyhow::Error::msg)?;
    // The conversation coordinator (including the live permission mailbox)
    // belongs to the other process. Use its scoped observer via this IPC.
    if let Some(rows) = value.get_mut("rows").and_then(Value::as_array_mut) {
        for row in rows.iter_mut().filter(|row| row["product"] == true) {
            row["proxy"] = Value::Bool(true);
        }
    }
    Ok(value)
}
pub async fn control(request: DeviceSuperAgentRequest) -> Response {
    route(request).await.map_err(|e| format!("{e:#}"))
}
pub fn boot() {
    let Ok(mut watch) = WATCH.lock() else {
        return;
    };
    if watch.is_some() {
        return;
    }
    let stop = CancellationToken::new();
    *watch = Some(stop.clone());
    tokio::spawn(async move {
        loop {
            if let Ok(dir) = root() {
                if dir.is_dir() && matches!(elect(&dir).await, Ok(Some(_))) {
                    break;
                }
            }
            tokio::select! {_=stop.cancelled()=>break,_=tokio::time::sleep(Duration::from_secs(3))=>{}}
        }
    });
}
pub async fn shutdown() {
    if let Ok(mut w) = WATCH.lock() {
        if let Some(stop) = w.take() {
            stop.cancel();
        }
    }
    let mut current = OWNER.lock().await;
    if let Some(owner) = current.take() {
        owner.stop.cancel();
        let _ = owner.job.await;
        owner.manager.close().await;
    }
}

#[cfg(test)]
pub(super) async fn exercise() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("profiles");
    let owner = elect(&root).await?.context("first owner")?;
    let other = File::options()
        .read(true)
        .write(true)
        .open(root.join("owner.lock"))?;
    assert!(fs2::FileExt::try_lock_exclusive(&other).is_err());
    let endpoint = root.join("endpoint.json");
    let (port, key): (u16, Uuid) = JsonFileStore.read_optional(&endpoint).await?.unwrap();
    for secret in [Uuid::new_v4(), key] {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let mut buf = secret.as_bytes().to_vec();
        let payload = br#"{"action":"view","instance":"default"}"#;
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(payload);
        socket.write_all(&buf).await?;
        let response = frame(&mut socket, 10240).await;
        if secret == key {
            let v: Response = serde_json::from_slice(&response?)?;
            assert_eq!(v.unwrap()["capabilities"]["version"], 1);
        } else {
            assert!(response.is_err());
        }
    }
    drop(owner);
    shutdown().await;
    let _ = elect(&root).await?.context("successor")?;
    let (_, new): (u16, Uuid) = JsonFileStore.read_optional(&endpoint).await?.unwrap();
    assert_ne!(new, key);
    shutdown().await;
    Ok(())
}
