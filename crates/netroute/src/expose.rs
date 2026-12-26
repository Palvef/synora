//! Lifecycle of manager-side HTTP proxy listeners.

use super::{base64_auth, serve_auth_proxy_conn, ProxyConfig, ProxyKind, RouteError};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tokio_util::task::AbortOnDropHandle;

struct Target {
    upstream: String,
    expected_auth: String,
}

impl Target {
    fn new(upstream: &str, user: &str, pass: &str) -> Arc<Self> {
        Arc::new(Self {
            upstream: upstream.to_owned(),
            expected_auth: if user.is_empty() && pass.is_empty() {
                String::new()
            } else {
                format!("Basic {}", base64_auth(user, pass))
            },
        })
    }
}

struct Binding {
    target: watch::Sender<Arc<Target>>,
    _accept: AbortOnDropHandle<()>,
}

#[derive(Default)]
pub struct ProxyListeners {
    active: HashMap<String, Binding>,
}

/// Reserve new sockets before any job changes. Dropping a rejected plan
/// closes its reservations without changing the active listeners.
pub struct PendingListeners<'a> {
    current: &'a mut ProxyListeners,
    targets: HashMap<String, Arc<Target>>,
    sockets: HashMap<String, TcpListener>,
}

impl ProxyListeners {
    pub async fn prepare(
        &mut self,
        proxies: &HashMap<String, ProxyConfig>,
    ) -> Result<PendingListeners<'_>, RouteError> {
        let mut targets = HashMap::new();
        let mut sockets = HashMap::new();
        for (name, proxy) in proxies {
            let (Some(addr), ProxyKind::Forward { url, .. }) = (&proxy.expose, &proxy.kind) else {
                continue;
            };
            let (user, pass) = match proxy.expose_auth.as_deref() {
                None => ("", ""),
                Some(auth) => auth
                    .split_once(':')
                    .filter(|(u, p)| !u.trim().is_empty() && !p.trim().is_empty())
                    .ok_or_else(|| {
                        RouteError::Other(format!("invalid proxy authentication for {name}"))
                    })?,
            };
            if targets
                .insert(addr.clone(), Target::new(url, user, pass))
                .is_some()
            {
                return Err(RouteError::Other(format!(
                    "duplicate proxy listener for {name}"
                )));
            }
            if !self.active.contains_key(addr) {
                let socket = TcpListener::bind(addr)
                    .await
                    .map_err(|e| RouteError::Other(format!("cannot bind proxy {name}: {e}")))?;
                sockets.insert(addr.clone(), socket);
            }
        }
        Ok(PendingListeners {
            current: self,
            targets,
            sockets,
        })
    }
}

impl PendingListeners<'_> {
    /// A changed route or password takes effect on the next connection.
    /// Already established transfers can finish when a listener is removed.
    pub fn commit(mut self) {
        self.current.active.retain(|addr, binding| {
            let Some(target) = self.targets.get(addr) else {
                return false;
            };
            binding.target.send_replace(target.clone());
            true
        });
        for (addr, socket) in self.sockets {
            if let Some(target) = self.targets.remove(&addr) {
                let (target, routes) = watch::channel(target);
                let task = tokio::spawn(accept(socket, routes));
                self.current.active.insert(
                    addr,
                    Binding {
                        target,
                        _accept: AbortOnDropHandle::new(task),
                    },
                );
            }
        }
    }
}

/// Serve one listener for the lifetime of a worker.
pub async fn serve_auth_proxy(
    listen: &str,
    upstream: &str,
    user: &str,
    pass: &str,
) -> Result<(), RouteError> {
    let listener = TcpListener::bind(listen).await?;
    let (_sender, routes) = watch::channel(Target::new(upstream, user, pass));
    accept(listener, routes).await;
    Ok(())
}

async fn accept(listener: TcpListener, routes: watch::Receiver<Arc<Target>>) {
    // Apply backpressure before accepting another pair of sockets.
    let slots = Arc::new(Semaphore::new(2048));
    while let Ok(permit) = slots.clone().acquire_owned().await {
        let Ok((client, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if routes.has_changed().is_err() {
            break;
        }
        let target = routes.borrow().clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = serve_auth_proxy_conn(client, &target.upstream, &target.expected_auth).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn reload_reserves_all_ports_and_rotates_auth_on_the_existing_socket() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = "127.0.0.1:0";
        let proxy = ProxyConfig {
            kind: ProxyKind::Forward {
                url: format!("http://{}", upstream.local_addr().unwrap()),
                env: vec![],
            },
            expose: Some(bind.to_owned()),
            expose_auth: Some("user:first".into()),
            timeout: 1,
            healthcheck: None,
        };
        let mut config = HashMap::from([("demo".to_owned(), proxy.clone())]);
        let mut listeners = ProxyListeners::default();
        let plan = listeners.prepare(&config).await.unwrap();
        let addr = plan.sockets[bind].local_addr().unwrap();
        plan.commit();

        config.get_mut("demo").unwrap().expose_auth = Some("user:next".into());
        config.insert("other".into(), proxy);
        assert!(listeners.prepare(&config).await.is_err());
        config.get_mut("other").unwrap().expose = Some(upstream.local_addr().unwrap().to_string());
        assert!(listeners.prepare(&config).await.is_err());
        assert_eq!(
            listeners.active[bind].target.borrow().expected_auth,
            format!("Basic {}", base64_auth("user", "first"))
        );

        config.remove("other");
        let plan = listeners.prepare(&config).await.unwrap();
        assert!(plan.sockets.is_empty());
        plan.commit();
        assert_eq!(
            listeners.active[bind].target.borrow().expected_auth,
            format!("Basic {}", base64_auth("user", "next"))
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            let auth = base64_auth("user", "first");
            conn.write_all(format!("CONNECT local.invalid:443 HTTP/1.1\r\nProxy-Authorization: Basic {auth}\r\n\r\n").as_bytes()).await.unwrap();
            let mut reply = String::new();
            conn.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with("HTTP/1.1 407"), "{reply}");
            listeners.prepare(&HashMap::new()).await.unwrap().commit();
            assert!(listeners.active.is_empty());
            loop {
                tokio::task::yield_now().await;
                if TcpListener::bind(addr).await.is_ok() { break; }
            }
        }).await.unwrap();
    }
}
