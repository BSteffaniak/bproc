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

/// Answers once the test lets it: it reports on `started` that it runs, and
/// returns when the test drops its end of `release`.
#[derive(Serialize, Deserialize)]
struct Gate;
impl Request for Gate {
    const NAME: &'static str = "test.gate";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = ();
}
type GateChannels = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
static GATE: Mutex<Option<GateChannels>> = Mutex::new(None);
impl Handler<Ctx> for Gate {
    fn handle(self, _: &mut Ctx, _: &Peer) -> Result<(), Fault> {
        let (started, release) = GATE.lock().unwrap().take().expect("gate armed");
        started.send(()).unwrap();
        let _ = release.recv();
        Ok(())
    }
}

fn registry() -> Arc<Registry<Ctx>> {
    Arc::new(
        Registry::new()
            .request::<Add>()
            .request::<Gate>()
            .stream::<Count>(),
    )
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

/// A call in flight when the runtime driving the client's connection goes
/// away fails; it does not wait forever for a reply nobody will read.
#[test]
fn calls_fail_when_the_connection_runtime_goes_away() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let client_runtime = tokio::runtime::Runtime::new().unwrap();
    // Declared after the server's runtime, so a failing test drops `release`
    // (letting the handler finish) before that runtime waits for it.
    let (started_tx, started) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    *GATE.lock().unwrap() = Some((started_tx, release_rx));
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    server_runtime.spawn(async move {
        let (r, w) = tokio::io::split(server_io);
        let _ = serve(
            registry(),
            Arc::new(Mutex::new(Ctx::default())),
            Peer::default(),
            "build-1",
            r,
            w,
        )
        .await;
    });
    let client = client_runtime.block_on(async move {
        let (r, w) = tokio::io::split(client_io);
        Client::connect(r, w, "build-1").await.unwrap()
    });

    let (done, answered) = std::sync::mpsc::channel();
    let caller = client.clone();
    std::thread::spawn(move || {
        let _ = done.send(caller.blocking_call(Gate));
    });
    // The broker has the call; its reply can only come back through the
    // client's runtime, which now goes away.
    started.recv().unwrap();
    drop(client_runtime);

    // The deadline only turns a hang into a failure.
    let result = answered
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the call hung after its connection's runtime went away");
    assert_eq!(result.unwrap_err().code, FaultCode::Disconnected);
    assert!(client.is_closed());
    assert_eq!(
        client.blocking_call(Add(1)).unwrap_err().code,
        FaultCode::Disconnected
    );
    drop(release);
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
