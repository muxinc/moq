//! Every redial of a reconnecting connection dials QUIC from a fresh UDP port.
//!
//! A load balancer that pins each flow by five-tuple sends a redial from the old socket
//! straight back to the server it first picked: one draining, which still accepts and drains
//! it at once, or one that died, which never answers. These dial raw QUIC on loopback,
//! straight to a server and through a flow-pinning forwarder.

#![cfg(feature = "noq")]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use moq_tokio::moq_net;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);

/// An accepted session and the address it came from.
type Accepted = (SocketAddr, moq_net::Session);

/// A QUIC server on loopback publishing `origin`.
///
/// Once `draining` is set it sends every new session a GOAWAY naming no URI as soon as it
/// is accepted, as a draining server does to anything that still reaches it.
async fn serve(
	origin: moq_net::origin::Producer,
	draining: Arc<AtomicBool>,
) -> (
	SocketAddr,
	mpsc::UnboundedReceiver<Accepted>,
	tokio::task::JoinHandle<()>,
) {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let mut server = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = server.local_addr().unwrap();

	let (accepted, sessions) = mpsc::unbounded_channel();
	let task = tokio::spawn(async move {
		while let Some(request) = server.accept().await {
			let remote = request.remote_addr().expect("a QUIC request has a remote address");
			let Ok(session) = request.with_publisher(&origin).ok().await else {
				continue;
			};
			if draining.load(Ordering::SeqCst) {
				session.drain().send(moq_net::goaway::Goaway::new()).unwrap();
			}
			let _ = accepted.send((remote, session));
		}
	});
	(addr, sessions, task)
}

/// A load balancer stand-in: it pins each client address to a backend on its first packet
/// and keeps it there, sending only new flows to the backend `steer` names. A backend marked
/// `down` is a dead server: its flows go nowhere and nothing comes back from it.
struct Balancer {
	addr: SocketAddr,
	steer: Arc<AtomicUsize>,
	down: Arc<[AtomicBool; 2]>,
	/// The client address of each new flow, as it is pinned.
	flows: mpsc::UnboundedReceiver<SocketAddr>,
	_task: tokio::task::JoinHandle<()>,
}

async fn pin_flows(backends: [SocketAddr; 2]) -> Balancer {
	let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let addr = front.local_addr().unwrap();
	let steer = Arc::new(AtomicUsize::new(0));
	let down: Arc<[AtomicBool; 2]> = Default::default();
	let (pinned, flows) = mpsc::unbounded_channel();

	let task = tokio::spawn({
		let (steer, down) = (steer.clone(), down.clone());
		async move {
			let mut flows: HashMap<SocketAddr, (Arc<UdpSocket>, usize)> = HashMap::new();
			let mut buf = vec![0; u16::MAX as usize];
			while let Ok((len, client)) = front.recv_from(&mut buf).await {
				let (upstream, backend) = match flows.get(&client) {
					Some(flow) => flow.clone(),
					None => {
						let backend = steer.load(Ordering::SeqCst);
						let upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
						upstream.connect(backends[backend]).await.unwrap();
						// Replies reach the client from the front address, as through a balancer.
						tokio::spawn({
							let (front, upstream, down) = (front.clone(), upstream.clone(), down.clone());
							async move {
								let mut buf = vec![0; u16::MAX as usize];
								while let Ok(len) = upstream.recv(&mut buf).await {
									if !down[backend].load(Ordering::SeqCst) {
										let _ = front.send_to(&buf[..len], client).await;
									}
								}
							}
						});
						flows.insert(client, (upstream.clone(), backend));
						let _ = pinned.send(client);
						(upstream, backend)
					}
				};
				if !down[backend].load(Ordering::SeqCst) {
					let _ = upstream.send(&buf[..len]).await;
				}
			}
		}
	});
	Balancer {
		addr,
		steer,
		down,
		flows,
		_task: task,
	}
}

/// A reconnecting client trusting the servers above, sending from `bind`.
fn client(subscriber: &moq_net::origin::Producer, bind: &str) -> moq_tokio::Client {
	client_with(subscriber, bind, Default::default())
}

/// A client that gives up on a silent peer after a second, as it would on a dead server.
fn impatient_client(subscriber: &moq_net::origin::Producer) -> moq_tokio::Client {
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Duration::from_secs(1);
	quic.keep_alive = Duration::from_millis(250);
	client_with(subscriber, "127.0.0.1:0", quic)
}

fn client_with(subscriber: &moq_net::origin::Producer, bind: &str, quic: moq_tokio::quic::Config) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some(bind.parse().unwrap());
	// A session younger than the initial delay counts as drained immediately and waits out
	// a backoff, which these tests are not about.
	config.backoff.initial = Duration::from_millis(50);
	config.init(quic).unwrap().with_subscriber(subscriber.clone())
}

fn url(addr: SocketAddr) -> url::Url {
	format!("moqt://{addr}/").parse().unwrap()
}

async fn recv(accepted: &mut mpsc::UnboundedReceiver<Accepted>) -> Accepted {
	tokio::time::timeout(WAIT, accepted.recv())
		.await
		.expect("no session arrived")
		.expect("the server stopped")
}

/// An empty-URI GOAWAY redials from another source port.
#[tokio::test]
async fn a_goaway_redials_from_a_fresh_port() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;

	let subscriber = moq_tokio::origin::spawn();
	let _connection = client(&subscriber, "127.0.0.1:0").connect(url(addr));

	let (first, drained) = recv(&mut accepted).await;
	drained.drain().send(moq_net::goaway::Goaway::new()).unwrap();
	let (second, _replacement) = recv(&mut accepted).await;
	assert_ne!(
		first.port(),
		second.port(),
		"the redial reused the drained session's port"
	);
}

/// A configured nonzero bind port is the only port the client sends from.
#[tokio::test]
async fn a_fixed_bind_port_never_moves() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;

	// Reserve a free port, then hand it to the client.
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let subscriber = moq_tokio::origin::spawn();
	let _connection = client(&subscriber, &format!("127.0.0.1:{port}")).connect(url(addr));

	let (first, drained) = recv(&mut accepted).await;
	assert_eq!(first.port(), port);
	drained.drain().send(moq_net::goaway::Goaway::new()).unwrap();
	let (second, _replacement) = recv(&mut accepted).await;
	assert_eq!(second.port(), port, "the redial left the configured port");
}

/// Behind a balancer that pins flows, a drained server that keeps accepting would drain
/// every redial from the old port. A fresh port is a new flow, which reaches the other one,
/// while the drained session keeps its own flow to the old server until the handover.
#[tokio::test]
async fn a_drain_behind_a_flow_pinning_balancer_reaches_another_server() {
	let origin_a = moq_tokio::origin::spawn();
	let origin_b = moq_tokio::origin::spawn();
	let draining_a = Arc::new(AtomicBool::new(false));
	let (addr_a, mut accepted_a, _task_a) = serve(origin_a.clone(), draining_a.clone()).await;
	let (addr_b, mut accepted_b, _task_b) = serve(origin_b.clone(), Default::default()).await;
	let balancer = pin_flows([addr_a, addr_b]).await;

	let subscriber = moq_tokio::origin::spawn();
	let _connection = client(&subscriber, "127.0.0.1:0").connect(url(balancer.addr));
	let (_, drained) = recv(&mut accepted_a).await;

	// Drain A: the balancer sends it no new flows, and it drains whatever still arrives.
	balancer.steer.store(1, Ordering::SeqCst);
	draining_a.store(true, Ordering::SeqCst);
	drained.drain().send(moq_net::goaway::Goaway::new()).unwrap();

	let _replacement = recv(&mut accepted_b).await;
	assert!(accepted_a.try_recv().is_err(), "a redial reached the draining server");

	// Announced only on A, so it can only arrive over the drained session's old flow.
	let late = origin_a.create_broadcast("late").unwrap();
	late.announce(Default::default()).unwrap();
	tokio::time::timeout(WAIT, subscriber.consume().routed("late"))
		.await
		.expect("the drained session lost its flow")
		.unwrap();
}

/// A session that ends without a GOAWAY redials from another source port too.
#[tokio::test]
async fn a_closed_session_redials_from_a_fresh_port() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;

	let subscriber = moq_tokio::origin::spawn();
	let _connection = client(&subscriber, "127.0.0.1:0").connect(url(addr));

	let (first, closed) = recv(&mut accepted).await;
	closed.abort(moq_net::Error::Cancel);
	let (second, _replacement) = recv(&mut accepted).await;
	assert_ne!(
		first.port(),
		second.port(),
		"the redial reused the closed session's port"
	);
}

/// Behind a balancer that pins flows, a server that dies without a GOAWAY black-holes every
/// redial from the old port. Once the session times out, a fresh port is a new flow, which
/// reaches the live server.
#[tokio::test]
async fn a_dead_server_behind_a_flow_pinning_balancer_is_left_for_another() {
	let (addr_a, mut accepted_a, _task_a) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let (addr_b, mut accepted_b, _task_b) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let balancer = pin_flows([addr_a, addr_b]).await;

	let subscriber = moq_tokio::origin::spawn();
	let _connection = impatient_client(&subscriber).connect(url(balancer.addr));
	let _dead = recv(&mut accepted_a).await;

	// A dies: the balancer sends it no new flows, and the ones pinned to it go nowhere.
	balancer.steer.store(1, Ordering::SeqCst);
	balancer.down[0].store(true, Ordering::SeqCst);

	let _replacement = recv(&mut accepted_b).await;
	assert!(accepted_a.try_recv().is_err(), "a redial reached the dead server");
}

/// A dial that fails retries from another source port, so a first dial pinned to a dead
/// server does not pin every retry there too.
#[tokio::test]
async fn a_failed_dial_retries_from_a_fresh_port() {
	let (addr_a, mut accepted_a, _task_a) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let (addr_b, mut accepted_b, _task_b) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let mut balancer = pin_flows([addr_a, addr_b]).await;
	balancer.down[0].store(true, Ordering::SeqCst);

	let subscriber = moq_tokio::origin::spawn();
	let _connection = impatient_client(&subscriber).connect(url(balancer.addr));

	// The first dial is pinned to the dead server; only later flows go to the live one.
	let first = tokio::time::timeout(WAIT, balancer.flows.recv())
		.await
		.unwrap()
		.unwrap();
	balancer.steer.store(1, Ordering::SeqCst);

	// Only a new flow can reach B, and the balancer saw it come from another port.
	let _session = recv(&mut accepted_b).await;
	let second = balancer.flows.try_recv().expect("B was reached without a new flow");
	assert_ne!(first.port(), second.port(), "the retry reused the failed dial's port");
	assert!(accepted_a.try_recv().is_err(), "a dial reached the dead server");
}

/// A server that died behind a balancer: it swallows every datagram and answers none, and
/// reports when each arrived and the address it came from.
async fn black_hole() -> (SocketAddr, mpsc::UnboundedReceiver<(tokio::time::Instant, SocketAddr)>) {
	let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let addr = socket.local_addr().unwrap();
	let (seen, datagrams) = mpsc::unbounded_channel();
	tokio::spawn(async move {
		let mut buf = vec![0; u16::MAX as usize];
		while let Ok((_, from)) = socket.recv_from(&mut buf).await {
			if seen.send((tokio::time::Instant::now(), from)).is_err() {
				break;
			}
		}
	});
	(addr, datagrams)
}

/// The next datagram from a source port other than `port`, within `wait`.
async fn next_port_other_than(
	datagrams: &mut mpsc::UnboundedReceiver<(tokio::time::Instant, SocketAddr)>,
	port: u16,
	wait: Duration,
) -> Option<(tokio::time::Instant, SocketAddr)> {
	tokio::time::timeout(wait, async {
		loop {
			let (at, from) = datagrams.recv().await?;
			if from.port() != port {
				return Some((at, from));
			}
		}
	})
	.await
	.ok()
	.flatten()
}

/// The lab's 98 s outage: a dial to a dead server spends the whole retry window, the loop
/// gives up, and the application connects again on the same client. That new connection must
/// not dial from the client's original socket, which the balancer still pins to the dead server.
#[tokio::test]
async fn a_connect_after_a_give_up_starts_from_a_fresh_port() {
	let (addr, mut datagrams) = black_hole().await;

	let subscriber = moq_tokio::origin::spawn();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	// A retry window shorter than one dial's own limit: the lone dial spends all of it.
	config.backoff.timeout = Duration::from_secs(1);
	let client = config.init(Default::default()).unwrap().with_subscriber(subscriber);

	let given_up = client.connect(url(addr));
	let (_, original) = tokio::time::timeout(WAIT, datagrams.recv()).await.unwrap().unwrap();
	tokio::time::timeout(WAIT, given_up.closed())
		.await
		.expect("the loop never gave up")
		.expect_err("the loop stopped without an error");

	// Late retransmits of the abandoned dial come from the original port; skip past them.
	tokio::time::sleep(Duration::from_millis(200)).await;
	while datagrams.try_recv().is_ok() {}

	let _again = client.connect(url(addr));
	let (_, from) = tokio::time::timeout(WAIT, datagrams.recv())
		.await
		.expect("the new connection never dialed")
		.unwrap();
	assert_ne!(
		from.port(),
		original.port(),
		"the new connection dialed from the original socket, which the balancer pins to the dead server"
	);
}

/// One dial to a dead server is cut off at the per-dial limit (2.5 s by default), well inside
/// the 10 s retry window, and the next dial of the same loop comes from a fresh port.
#[tokio::test]
async fn a_black_holed_dial_times_out_and_the_next_comes_from_a_fresh_port() {
	let (addr, mut datagrams) = black_hole().await;

	let subscriber = moq_tokio::origin::spawn();
	let _connection = client(&subscriber, "127.0.0.1:0").connect(url(addr));

	let (first_at, first) = tokio::time::timeout(WAIT, datagrams.recv()).await.unwrap().unwrap();
	let (second_at, _) = next_port_other_than(&mut datagrams, first.port(), Duration::from_secs(5))
		.await
		.expect("no second dial from a fresh port within 5s");
	let gap = second_at - first_at;
	assert!(
		gap >= Duration::from_millis(2400) && gap < Duration::from_millis(5000),
		"the second dial came {gap:?} after the first, not at the 2.5s per-dial limit"
	);
}

/// Until a connection redials or fails, every new connection of a client dials from the one
/// socket its clones share.
#[tokio::test]
async fn healthy_connections_share_the_client_socket() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;

	let subscriber = moq_tokio::origin::spawn();
	let client = client(&subscriber, "127.0.0.1:0");
	let _first = client.connect(url(addr));
	let (first, _session) = recv(&mut accepted).await;
	let _second = client.clone().connect(url(addr));
	let (second, _session) = recv(&mut accepted).await;
	assert_eq!(first.port(), second.port(), "a healthy client left its shared socket");
}

/// A server that dies without a close is noticed in about 4 s with the default config: the
/// dial offers a 3 s idle timeout, which QUIC takes over the server's longer one, and a 1 s
/// keep-alive, whose first unanswered ping restarts that timer once.
#[tokio::test]
async fn a_dead_server_is_noticed_in_about_three_seconds() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let balancer = pin_flows([addr, addr]).await;

	let subscriber = moq_tokio::origin::spawn();
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	let client = config.init(Default::default()).unwrap().with_subscriber(subscriber);
	let mut connection = client.connect(url(balancer.addr));
	let _session = recv(&mut accepted).await;
	let status = tokio::time::timeout(WAIT, connection.status()).await.unwrap().unwrap();
	assert_eq!(status, moq_tokio::Status::Connected);

	// The server dies: nothing reaches it and nothing comes back.
	balancer.down[0].store(true, Ordering::SeqCst);
	let died = tokio::time::Instant::now();
	let status = tokio::time::timeout(Duration::from_secs(15), connection.status())
		.await
		.expect("the drop was never noticed")
		.unwrap();
	assert_eq!(status, moq_tokio::Status::Disconnected);
	let noticed = died.elapsed();
	assert!(
		noticed >= Duration::from_millis(2500) && noticed < Duration::from_secs(7),
		"the dead server was noticed after {noticed:?}, not after the 3s idle timeout"
	);
}

/// A client with shared timers, as a relay's cluster links dial, keeps the 10 s idle timeout:
/// a server that dies without a close is noticed after about 10 s, not 3 s.
#[tokio::test]
async fn shared_timers_notice_a_dead_server_after_ten_seconds() {
	let (addr, mut accepted, _task) = serve(moq_tokio::origin::spawn(), Default::default()).await;
	let balancer = pin_flows([addr, addr]).await;

	let subscriber = moq_tokio::origin::spawn();
	let mut config = moq_tokio::client::Config::default();
	config.connect.tls.insecure = Some(true);
	config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
	config.shared_timers = true;
	let client = config.init().unwrap().with_subscriber(subscriber);
	let mut connection = client.connect(url(balancer.addr));
	let _session = recv(&mut accepted).await;
	let status = tokio::time::timeout(WAIT, connection.status()).await.unwrap().unwrap();
	assert_eq!(status, moq_tokio::Status::Connected);

	// The server dies: nothing reaches it and nothing comes back.
	balancer.down[0].store(true, Ordering::SeqCst);
	let died = tokio::time::Instant::now();
	let status = tokio::time::timeout(Duration::from_secs(20), connection.status())
		.await
		.expect("the drop was never noticed")
		.unwrap();
	assert_eq!(status, moq_tokio::Status::Disconnected);
	let noticed = died.elapsed();
	assert!(
		noticed >= Duration::from_secs(9) && noticed < Duration::from_secs(16),
		"the dead server was noticed after {noticed:?}, not after the 10s idle timeout"
	);
}
