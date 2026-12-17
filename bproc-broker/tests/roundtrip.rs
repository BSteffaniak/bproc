//! A real server and client over an in-memory pipe, plus the local executor.

use bproc_broker::{
    Client, Controls, Fault, FaultCode, Handler, Local, Peer, Privilege, Registry, Request, Shared,
    Sink, Stream, StreamHandler, serve,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Ctx {
    total: i64,
}

#[derive(Serialize, Deserialize)]
struct Add(i64);
impl Request for Add {
    const NAME: &'static str = "test.add";
    const PRIVILEGE: Privilege = Privilege::Required;
    type Output = i64;
}
impl Handler<Ctx> for Add {
    fn handle(self, ctx: &mut Ctx, _: &Peer) -> Result<i64, Fault> {
        if self.0 < 0 {
            return Err(Fault::denied("negative"));
        }
        ctx.total += self.0;
        Ok(ctx.total)
    }
}

/// Counts up from `start`; a control message jumps.
#[derive(Serialize, Deserialize)]
struct Count {
    start: u32,
}
impl Stream for Count {
    const NAME: &'static str = "test.count";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Item = u32;
    type Control = u32;
}
impl StreamHandler<Ctx> for Count {
    fn start(
        self,
        _: &Shared<Ctx>,
        _: &Peer,
        sink: Sink<u32>,
        controls: Controls<u32>,
    ) -> Result<(), Fault> {
        let mut next = self.start;
        std::thread::spawn(move || {
            loop {
                match controls.try_next() {
                    Ok(Some(jump)) => next = jump,
                    Ok(None) => {}
                    Err(()) => return,
                }
                if !sink.send(&next) {
                    return;
                }
                next += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        Ok(())
    }
}

fn registry() -> Arc<Registry<Ctx>> {
    Arc::new(Registry::new().request::<Add>().stream::<Count>())
}

async fn connected() -> (Client, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        serve(
            registry(),
            Arc::new(Mutex::new(Ctx::default())),
            Peer::default(),
            "build-1",
            server_read,
            server_write,
        )
        .await
        .unwrap();
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let client = Client::connect(client_read, client_write, "build-1")
        .await
        .unwrap();
    (client, server)
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_and_faults_cross_the_wire() {
    let (client, _server) = connected().await;
    assert_eq!(client.call(Add(2)).await.unwrap(), 2);
    assert_eq!(client.call(Add(3)).await.unwrap(), 5);
    let fault = client.call(Add(-1)).await.unwrap_err();
    assert_eq!(fault.code, FaultCode::Denied);
    let blocking = client.clone();
    let total = tokio::task::spawn_blocking(move || blocking.blocking_call(Add(1)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(total, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn feeds_stream_take_control_and_stop_on_drop() {
    let (client, _server) = connected().await;
    let mut feed = client.open(Count { start: 10 }).unwrap();
    assert_eq!(feed.next().await.unwrap().unwrap(), 10);
    feed.control(&100).unwrap();
    let mut seen = Vec::new();
    while seen.last() != Some(&101) {
        seen.push(feed.next().await.unwrap().unwrap());
    }
    drop(feed);
    // The connection keeps working after a feed is cancelled.
    assert_eq!(client.call(Add(1)).await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_builds_are_refused() {
    let (client_io, server_io) = tokio::io::duplex(1024);
    let (r, w) = tokio::io::split(server_io);
    tokio::spawn(serve(
        registry(),
        Arc::new(Mutex::new(Ctx::default())),
        Peer::default(),
        "build-2",
        r,
        w,
    ));
    let (r, w) = tokio::io::split(client_io);
    let error = Client::connect(r, w, "build-1").await.err().unwrap();
    assert!(
        error.to_string().contains("different bproc build"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_broker_fails_calls_instead_of_hanging() {
    let (client, server) = connected().await;
    server.abort();
    let _ = server.await;
    let fault = client.call(Add(1)).await.unwrap_err();
    assert_eq!(fault.code, FaultCode::Disconnected);
    assert!(client.is_closed());
}

#[test]
fn local_runs_the_same_handlers() {
    let local = Local::new(registry(), Arc::new(Mutex::new(Ctx::default())));
    assert_eq!(local.call(Add(4)).unwrap(), 4);
    assert_eq!(local.call(Add(-4)).unwrap_err().code, FaultCode::Denied);
    let mut feed = local.open(Count { start: 1 }).unwrap();
    assert_eq!(feed.blocking_next().unwrap().unwrap(), 1);
    assert_eq!(feed.blocking_next().unwrap().unwrap(), 2);
}
