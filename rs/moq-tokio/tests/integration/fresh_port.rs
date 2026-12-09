//! A permanently dropped UDP flow must not strand a reconnecting client.

use std::{
	collections::{HashMap, HashSet},
	net::SocketAddr,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use moq_tokio::{Client, Connecting, Connection};
use tokio::{net::UdpSocket, sync::mpsc};

const DIAL: Duration = Duration::from_secs(1);

/// The first retry delay of [`paced`], which a session's drop waits out before its first walk.
const INITIAL: Duration = Duration::from_secs(1);

/// The retry delay cap of [`paced`]. Its multiplier reaches it by the first failed walk, so
/// every backoff after one waits at least half of it.
const MAX: Duration = Duration::from_secs(8);

/// Resume only around real I/O; failed dials expire on the paused clock.
async fn socket_step<T>(future: impl IntoFuture<Output = T>) -> T {
	tokio::time::resume();
	let result = kio::clock::timeout(Duration::from_secs(10), future)
		.await
		.expect("socket operation stalled");
	tokio::time::pause();
	result
}

async fn peer() -> (SocketAddr, mpsc::UnboundedReceiver<(SocketAddr, moq_net::Session)>) {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (send, recv) = mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			let remote = request.remote_addr().unwrap();
			let session = request.ok().await.unwrap();
			send.send((remote, session)).unwrap();
		}
	});
	(addr, recv)
}

/// Each source gets an independent upstream socket, as in the relay's cluster_fresh_port
/// test, and a blocked source is black-holed, as is every source while `blackhole` is set.
/// Report each source only once.
struct Proxy {
	addr: SocketAddr,
	sources: mpsc::UnboundedReceiver<SocketAddr>,
	blocked: Arc<Mutex<HashSet<SocketAddr>>>,
	blackhole: Arc<AtomicBool>,
}

async fn proxy(upstream: SocketAddr) -> Proxy {
	let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let addr = front.local_addr().unwrap();
	let (send, recv) = mpsc::unbounded_channel();
	let blocked = Arc::new(Mutex::new(HashSet::new()));
	let drop_sources = blocked.clone();
	let blackhole = Arc::new(AtomicBool::new(false));
	let drop_all = blackhole.clone();
	tokio::spawn(async move {
		let mut heard = HashSet::new();
		let mut flows = HashMap::<SocketAddr, Arc<UdpSocket>>::new();
		let mut buf = vec![0; 65536];
		loop {
			let (len, source) = front.recv_from(&mut buf).await.unwrap();
			if heard.insert(source) {
				send.send(source).unwrap();
			}
			if drop_all.load(Ordering::Relaxed) || drop_sources.lock().unwrap().contains(&source) {
				continue;
			}
			let back = match flows.get(&source) {
				Some(back) => back.clone(),
				None => {
					let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
					back.connect(upstream).await.unwrap();
					let (front, reply) = (front.clone(), back.clone());
					tokio::spawn(async move {
						let mut buf = vec![0; 65536];
						loop {
							let len = reply.recv(&mut buf).await.unwrap();
							front.send_to(&buf[..len], source).await.unwrap();
						}
					});
					flows.insert(source, back.clone());
					back
				}
			};
			back.send(&buf[..len]).await.unwrap();
		}
	});
	Proxy {
		addr,
		sources: recv,
		blocked,
		blackhole,
	}
}

fn client(bind: SocketAddr) -> Client {
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some(bind);
	config.tls.insecure = Some(true);
	config.timeout = Some(DIAL.into());
	config.backoff.initial = Some(Duration::ZERO.into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.websocket.enabled = Some(false);
	config.init(Default::default()).unwrap()
}

/// A client whose retries wait: [`INITIAL`] after a dropped session, and at least half of
/// [`MAX`] after each failed walk, so a dial that skips a backoff shows on the clock.
fn paced() -> Client {
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.insecure = Some(true);
	config.timeout = Some(DIAL.into());
	config.backoff.initial = Some(INITIAL.into());
	config.backoff.multiplier = 16;
	config.backoff.max = Some(MAX.into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.websocket.enabled = Some(false);
	config.init(Default::default()).unwrap()
}

fn connect(client: &Client, addr: SocketAddr) -> Connecting {
	client.connect(format!("moqt://{addr}/").parse::<url::Url>().unwrap())
}

/// Black-hole `source` and end the session it carried, waiting until `connection` sees it go.
///
/// Until a session has been healthy, a failure ends the loop rather than retrying, so a test
/// of how the loop redials holds a session past the default healthy bar and drops its flow
/// with this.
async fn drop_flow(proxy: &Proxy, source: SocketAddr, session: moq_net::Session, connection: &Connection) {
	tokio::time::advance(Duration::from_secs(1)).await;
	proxy.blocked.lock().unwrap().insert(source);
	let monitor = connection.monitor();
	let revision = monitor.state().revision;
	drop(session);
	socket_step(monitor.state_changed(revision)).await.unwrap();
}

/// Wait until `connection` serves on a session again.
async fn reconnected(connection: &Connection) {
	let monitor = connection.monitor();
	let mut state = monitor.state();
	while !matches!(state.phase, moq_tokio::connection::Phase::Connected { .. }) {
		state = monitor.state_changed(state.revision).await.unwrap();
	}
}

/// Advance one failed dial and wait until the reconnect loop observes it.
async fn fail(connection: &Connection) {
	let monitor = connection.monitor();
	let before = monitor.state().revision;
	tokio::time::advance(DIAL).await;
	let state = monitor.state_changed(before).await.unwrap();
	assert!(matches!(
		state.phase,
		moq_tokio::connection::Phase::Connecting { failure: Some(_), .. }
			| moq_tokio::connection::Phase::Disconnected { failure: Some(_), .. }
	));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_flow_recovers_without_moving_a_healthy_connection() {
	let (peer, mut sessions) = peer().await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let healthy = socket_step(connect(&client, peer)).await.unwrap();
	let (healthy_addr, healthy_session) = socket_step(sessions.recv()).await.unwrap();
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let first = socket_step(proxy.sources.recv()).await.unwrap();
	assert_eq!(first, healthy_addr);
	let (_, session) = socket_step(sessions.recv()).await.unwrap();
	drop_flow(&proxy, first, session, &reconnect).await;

	// The first failed walk is enough: the next one comes from another port.
	fail(&reconnect).await;
	let second = socket_step(proxy.sources.recv()).await.unwrap();
	assert_ne!(first.port(), second.port());
	socket_step(reconnected(&reconnect)).await;
	let (_, recovered_session) = socket_step(sessions.recv()).await.unwrap();
	assert_eq!(healthy.connects(), 1);
	assert_eq!(reconnect.connects(), 2);
	assert!(matches!(
		healthy.monitor().state().phase,
		moq_tokio::connection::Phase::Connected { .. }
	));

	// The original client still owns and closes endpoints created by its reconnect loops.
	socket_step(client.close()).await;
	socket_step(healthy_session.closed()).await;
	socket_step(recovered_session.closed()).await;
	socket_step(healthy.closed())
		.await
		.expect_err("a closed endpoint redialed");
	socket_step(reconnect.closed())
		.await
		.expect_err("a fresh endpoint redialed after shutdown");
	drop((healthy, reconnect));
}

/// The next new source, with how long it took on the paused clock.
///
/// The clock stays paused, so only a timer it skips to adds to that: loopback datagrams are
/// ready before the runtime would idle, while a backoff is a timer.
async fn next_source(proxy: &mut Proxy) -> (SocketAddr, Duration) {
	let start = kio::clock::now();
	let next = kio::clock::timeout(Duration::from_secs(60), proxy.sources.recv())
		.await
		.expect("no dial from another port")
		.unwrap();
	(next, kio::clock::now().saturating_duration_since(start))
}

/// Wait out the backoff after a dropped session, then fail the first walk, and return the
/// next source with how long after the failure it dialed.
async fn fail_walk_and_move(proxy: &mut Proxy, connection: &Connection) -> (SocketAddr, Duration) {
	tokio::time::advance(INITIAL).await;
	fail(connection).await;
	next_source(proxy).await
}

/// The walk after a dropped session dials from the old port, which a five-tuple balancer may
/// still pin to a dead peer. Once it fails, the next dial comes from a fresh port without
/// waiting out the backoff that failure started, every time a session drops.
#[tokio::test(start_paused = true)]
async fn the_first_failed_walk_redials_from_a_fresh_port_at_once() {
	let (peer, mut sessions) = peer().await;
	let client = paced();
	let mut proxy = proxy(peer).await;
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let mut source = socket_step(proxy.sources.recv()).await.unwrap();
	let (_, mut session) = socket_step(sessions.recv()).await.unwrap();

	// Twice: a session in between makes the next fresh port dial at once again.
	for connects in [2, 3] {
		drop_flow(&proxy, source, session, &connection).await;
		let (next, after) = fail_walk_and_move(&mut proxy, &connection).await;
		assert_ne!(next.port(), source.port());
		assert!(after < MAX / 2, "the fresh port's dial waited {after:?}");
		socket_step(reconnected(&connection)).await;
		(_, session) = socket_step(sessions.recv()).await.unwrap();
		assert_eq!(connection.connects(), connects);
		source = next;
	}
	assert!(proxy.sources.try_recv().is_err(), "a walk took more than one port");
	drop(session);
	socket_step(client.close()).await;
}

/// A fresh port's walk that fails too takes another port, but only after the backoff: a peer
/// that stays unreachable is never redialed in a spin.
#[tokio::test(start_paused = true)]
async fn a_failed_walk_from_a_fresh_port_backs_off_before_the_next() {
	let (peer, mut sessions) = peer().await;
	let client = paced();
	let mut proxy = proxy(peer).await;
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let first = socket_step(proxy.sources.recv()).await.unwrap();
	let (_, session) = socket_step(sessions.recv()).await.unwrap();
	proxy.blackhole.store(true, Ordering::Relaxed);
	drop_flow(&proxy, first, session, &connection).await;

	let (second, after) = fail_walk_and_move(&mut proxy, &connection).await;
	assert_ne!(second.port(), first.port());
	assert!(after < MAX / 2, "the first fresh port's dial waited {after:?}");

	// The backoff after a failed walk waits at least half of `MAX`.
	fail(&connection).await;
	let (third, after) = next_source(&mut proxy).await;
	assert!(after >= MAX / 2, "a second fresh port dialed after only {after:?}");
	assert_ne!(third.port(), first.port());
	assert_ne!(third.port(), second.port());
	drop(connection);
	socket_step(client.close()).await;
}

/// A GOAWAY's redial comes from a fresh port, so a balancer that pins flows by five-tuple
/// steers it off the draining peer on the first try, under either [`Restart`].
async fn a_goaway_redials_from_a_fresh_port(restart: moq_tokio::connection::Restart) {
	let (peer, mut sessions) = peer().await;
	let client = client("127.0.0.1:0".parse().unwrap()).with_restart(restart);
	let mut proxy = proxy(peer).await;
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let first = socket_step(proxy.sources.recv()).await.unwrap();
	let (_, drained) = socket_step(sessions.recv()).await.unwrap();

	// Past the healthy bar, so the GOAWAY migrates at once under either restart.
	tokio::time::advance(Duration::from_secs(1)).await;
	drained.goaway(moq_net::goaway::Goaway::new()).unwrap();
	let second = socket_step(proxy.sources.recv()).await.unwrap();
	assert_ne!(
		first.port(),
		second.port(),
		"the redial reused the drained session's port"
	);
	let (_, replacement) = socket_step(sessions.recv()).await.unwrap();
	socket_step(reconnected(&connection)).await;
	assert_eq!(connection.connects(), 2);
	assert!(proxy.sources.try_recv().is_err(), "the redial took more than one port");

	// The drained session kept its own port while it served.
	drop(drained);
	drop(replacement);
	socket_step(client.close()).await;
}

#[tokio::test(start_paused = true)]
async fn a_goaway_redial_takes_a_fresh_port() {
	a_goaway_redials_from_a_fresh_port(moq_tokio::connection::Restart::Redial).await;
}

#[tokio::test(start_paused = true)]
async fn a_goaway_handoff_takes_a_fresh_port() {
	a_goaway_redials_from_a_fresh_port(moq_tokio::connection::Restart::Handoff).await;
}

/// A connection that gives up leaves the client's shared socket pinned wherever its flow
/// went, so the app's next connect on the same client starts from a fresh port, while
/// connections made before any failure share one socket.
#[tokio::test(start_paused = true)]
async fn a_connect_after_a_give_up_starts_from_a_fresh_port() {
	let (peer, mut sessions) = peer().await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let healthy = socket_step(connect(&client, peer)).await.unwrap();
	let (shared, _healthy_session) = socket_step(sessions.recv()).await.unwrap();

	let mut proxy = proxy(peer).await;
	proxy.blackhole.store(true, Ordering::Relaxed);
	let connecting = connect(&client, proxy.addr);
	let first = socket_step(proxy.sources.recv()).await.unwrap();
	assert_eq!(first, shared, "a connection before any failure took its own port");
	tokio::time::advance(DIAL).await;
	connecting.await.expect_err("a black-holed first dial connected");

	proxy.blackhole.store(false, Ordering::Relaxed);
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let second = socket_step(proxy.sources.recv()).await.unwrap();
	assert_ne!(
		second.port(),
		first.port(),
		"the connect after a give-up dialed the pinned port"
	);
	let (_, _session) = socket_step(sessions.recv()).await.unwrap();
	assert_eq!(connection.connects(), 1);
	assert!(
		matches!(
			healthy.monitor().state().phase,
			moq_tokio::connection::Phase::Connected { .. }
		),
		"the healthy connection moved"
	);
	socket_step(client.close()).await;
}

/// Exhaust descriptors in a child so the limit never affects another test or runner.
#[cfg(unix)]
#[test]
fn a_failed_socket_allocation_keeps_the_old_port_available_for_redial() {
	const CHILD: &str = "MOQ_FRESH_PORT_FD_CHILD";
	if std::env::var_os(CHILD).is_none() {
		let output = std::process::Command::new(std::env::current_exe().unwrap())
			.args([
				"--exact",
				"fresh_port::a_failed_socket_allocation_keeps_the_old_port_available_for_redial",
				"--nocapture",
			])
			.env(CHILD, "1")
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"descriptor-limited child failed:\n{}\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);
		return;
	}

	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(async {
			tokio::time::pause();
			let (peer, mut sessions) = peer().await;
			let client = client("127.0.0.1:0".parse().unwrap());
			let mut proxy = proxy(peer).await;
			let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
			let first = socket_step(proxy.sources.recv()).await.unwrap();
			let (_, session) = socket_step(sessions.recv()).await.unwrap();
			drop_flow(&proxy, first, session, &reconnect).await;

			let mut limit = libc::rlimit {
				rlim_cur: 0,
				rlim_max: 0,
			};
			// SAFETY: these pointers address initialized limits in this isolated child.
			assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
			let exhausted = libc::rlimit { rlim_cur: 0, ..limit };
			// SAFETY: only the soft limit changes, so restoring it needs no privileges.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &exhausted) }, 0);
			fail(&reconnect).await;
			fail(&reconnect).await;
			// SAFETY: restore the limits read above before the peer allocates its flow socket.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

			proxy.blocked.lock().unwrap().remove(&first);
			socket_step(reconnected(&reconnect)).await;
			let (_, _session) = socket_step(sessions.recv()).await.unwrap();
			assert!(proxy.sources.try_recv().is_err(), "the old socket was replaced");
			assert_eq!(reconnect.connects(), 2);
			socket_step(client.close()).await;
		});
}

#[tokio::test(start_paused = true)]
async fn a_fixed_bind_port_survives_consecutive_failed_dials() {
	let (peer, mut sessions) = peer().await;
	let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let bind = reserved.local_addr().unwrap();
	drop(reserved);
	let client = client(bind);
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	assert_eq!(socket_step(proxy.sources.recv()).await.unwrap(), bind);
	let (_, session) = socket_step(sessions.recv()).await.unwrap();
	drop_flow(&proxy, bind, session, &reconnect).await;
	for _ in 0..4 {
		fail(&reconnect).await;
	}
	assert!(proxy.sources.try_recv().is_err(), "a fixed bind port changed");
	assert_eq!(reconnect.connects(), 1);
	drop(reconnect);
	socket_step(client.close()).await;
}
