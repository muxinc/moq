//! A steered drain over WebSocket, as a load balancer runs one: two meshed relays behind a
//! TCP proxy that sends each new connection to relay A until A drains, then to relay B.
//! A publisher and a subscriber dial the proxy with `ws://` (QMux over WebSocket) and redial
//! it on A's GOAWAY, so the one that was on A lands on B, a fresh TCP connection each time.
//!
//! The subscriber reads the way a media client does: it subscribes when the broadcast is
//! announced, and again shortly after a subscription ends while it is still announced. The
//! objects it reads must keep flowing through the move on the one subscription: no long gap,
//! none lost, none twice. That holds only where every relay link carries the publisher's
//! identity, as moq-lite-07 does: over moq-transport the receiving relay mints one, so a reader
//! on that copy stays on it until the draining relay closes it at its deadline.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_net::Timestamp;
use moq_net::frame::Frame;
use moq_relay::{Config, Relay, shutdown};

/// Only a hang reaches it.
const TIMEOUT: Duration = Duration::from_secs(20);
/// One object every 20 ms, 50 to a group: an audio stream's shape.
const FRAME: Duration = Duration::from_millis(20);
const PER_GROUP: u64 = 50;
/// The drain's deadline: a reader stuck on the draining relay's copy loses it here.
const DRAIN: Duration = Duration::from_secs(2);
/// The relay link as a fleet of 0.22 relays sets it: moq-lite-07, which carries the
/// publisher's identity, and moq-transport-22 for a peer that predates it.
const MESH: &[&str] = &["moq-lite-07", "moq-transport-22"];

/// One relay on loopback: QUIC for the mesh, plain HTTP for WebSocket clients.
struct Node {
	quic: u16,
	http: u16,
	trigger: shutdown::Trigger,
	running: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Node {
	async fn start(name: &str, peers: &[u16], mesh: &[&str]) -> Self {
		let mut config = Config::default();
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.ws = true;
		config.drain_timeout = Some(DRAIN.into());
		config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
		config.connect.tls.insecure = Some(true);
		config.connect.websocket.enabled = Some(false);
		config.stats.node = Some(name.into());
		// The version the relays link over; clients negotiate their own.
		config.connect.version = mesh.iter().map(|version| version.parse().unwrap()).collect();
		config.cluster.connect = peers
			.iter()
			.map(|port| moq_relay::cluster::Peer::new(format!("https://127.0.0.1:{port}/")))
			.collect();
		let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
		// Relays dial the root and are peers; clients dial `/lab` and are not.
		let mut admissions = relay.admissions().expect("embedded auth");
		tokio::spawn(async move {
			let mut leases = Vec::new();
			while let Some(admission) = admissions.next().await {
				let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
				if admission.request.path.trim_matches('/').is_empty() {
					grant.link = Some(moq_auth::Link::Peer);
				}
				let (lease, consumer) = moq_auth::lease::Producer::new(grant);
				admission.grant(consumer);
				leases.push(lease);
			}
		});
		let quic = relay.quic_addr().expect("bound UDP").port();
		let http = relay.web_addrs().http.expect("HTTP listener").port();
		let trigger = relay.shutdown_trigger().clone();
		let ready = relay.ready();
		let running = tokio::spawn(relay.run());
		ready.wait().await.expect("relay ready");
		Self {
			quic,
			http,
			trigger,
			running,
		}
	}
}

/// A TCP proxy standing in for the load balancer: each new connection goes to whichever
/// port `target` names when it arrives, and stays there.
struct Steer {
	port: u16,
	target: Arc<AtomicU16>,
	task: tokio::task::JoinHandle<()>,
}

impl Steer {
	async fn start(target: u16) -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let target = Arc::new(AtomicU16::new(target));
		let task = tokio::spawn({
			let target = target.clone();
			async move {
				loop {
					let Ok((mut inbound, _)) = listener.accept().await else {
						return;
					};
					let to = target.load(Ordering::SeqCst);
					tokio::spawn(async move {
						let _ = inbound.set_nodelay(true);
						let Ok(mut outbound) = tokio::net::TcpStream::connect(("127.0.0.1", to)).await else {
							return;
						};
						let _ = outbound.set_nodelay(true);
						let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
					});
				}
			}
		});
		Self { port, target, task }
	}

	fn steer(&self, to: u16) {
		self.target.store(to, Ordering::SeqCst);
	}

	fn url(&self) -> url::Url {
		format!("ws://127.0.0.1:{}/lab", self.port).parse().unwrap()
	}
}

impl Drop for Steer {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// A WebSocket-only client with every other setting moq-tokio's default: it redials on loss
/// and follows a GOAWAY.
fn ws_client() -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.websocket.enabled = Some(true);
	config.websocket.delay = Some(Duration::ZERO.into());
	config.init(Default::default()).expect("client init")
}

fn now_ms() -> f64 {
	kio::clock::now().duration_since(*EPOCH).as_secs_f64() * 1000.0
}

static EPOCH: std::sync::LazyLock<kio::clock::Instant> = std::sync::LazyLock::new(kio::clock::now);

/// What the subscriber read: each object's first arrival and how often it arrived.
#[derive(Default)]
struct Received {
	first: BTreeMap<u64, f64>,
	count: BTreeMap<u64, u64>,
	/// Subscriptions made: one unless a subscription ended under the reader.
	subscriptions: u64,
}

impl Received {
	fn note(&mut self, line: String) {
		eprintln!("[{:9.1}] {line}", now_ms());
	}
}

/// The subscriber's read loop: subscribe at each announcement, and 500 ms after a
/// subscription ends while the broadcast is still announced.
fn spawn_reader(origin: moq_net::origin::Consumer, received: Arc<Mutex<Received>>) -> tokio::task::JoinHandle<()> {
	tokio::spawn(async move {
		let mut announced = origin.announced();
		let (ended_tx, mut ended_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
		let mut generation = 0u64;
		let mut active: Option<String> = None;
		let mut current: Option<tokio::task::JoinHandle<()>> = None;
		let mut retry: Option<kio::clock::Instant> = None;
		loop {
			let subscribe_to = tokio::select! {
				event = announced.next() => {
					let (prefix, live) = match event {
						Some(moq_net::announce::Event::Present(a)) => (a.prefix.to_string(), true),
						Some(moq_net::announce::Event::Absent(a)) => (a.prefix.to_string(), false),
						Some(_) => continue,
						None => return,
					};
					received.lock().unwrap().note(format!("announced {prefix} live={live}"));
					if live {
						active = Some(prefix.clone());
						Some(prefix)
					} else {
						active = None;
						None
					}
				}
				g = ended_rx.recv() => {
					if g == Some(generation) && active.is_some() {
						retry = Some(kio::clock::now().saturating_add(Duration::from_millis(500)));
					}
					None
				}
				_ = async {
					match retry {
						Some(at) => kio::clock::sleep_until(at).await,
						None => std::future::pending().await,
					}
				} => {
					retry = None;
					active.clone()
				}
			};
			let Some(prefix) = subscribe_to else { continue };
			generation += 1;
			retry = None;
			if let Some(old) = current.take() {
				old.abort();
			}
			let (origin, received, ended, generation) =
				(origin.clone(), received.clone(), ended_tx.clone(), generation);
			current = Some(tokio::spawn(async move {
				let result: anyhow::Result<()> = async {
					let broadcast = origin.request(prefix.as_str(), None).await?;
					let mut track = broadcast.track("seq")?.subscribe(None).await?;
					{
						let mut noted = received.lock().unwrap();
						noted.subscriptions += 1;
						noted.note(format!("subscribed gen={generation}"));
					}
					while let Some(mut group) = track.recv_group().await? {
						let received = received.clone();
						let start = group.start;
						tokio::spawn(async move {
							loop {
								match group.read_frame().await {
									Ok(Some(frame)) => {
										let seq = u64::from_be_bytes(frame.payload[..8].try_into().unwrap());
										let at = now_ms();
										let mut received = received.lock().unwrap();
										received.first.entry(seq).or_insert(at);
										*received.count.entry(seq).or_default() += 1;
									}
									Ok(None) => return,
									Err(err) => {
										received.lock().unwrap().note(format!("group {start} ended: {err}"));
										return;
									}
								}
							}
						});
					}
					Ok(())
				}
				.await;
				received
					.lock()
					.unwrap()
					.note(format!("unsubscribed gen={generation}: {result:?}"));
				let _ = ended.send(generation);
			}));
		}
	})
}

/// The publisher's write loop: object `seq` at `seq * FRAME`, `PER_GROUP` to a group.
fn spawn_writer(track: moq_net::track::Producer) -> tokio::task::JoinHandle<()> {
	tokio::spawn(async move {
		let start = kio::clock::now();
		let mut group: Option<moq_net::group::Producer> = None;
		// Until the test aborts it.
		for seq in 0u64..u64::MAX {
			kio::clock::sleep_until(start.saturating_add(FRAME * seq as u32)).await;
			let mut payload = seq.to_be_bytes().to_vec();
			payload.resize(160, 0);
			let g = seq / PER_GROUP;
			let frame = Frame::new(Timestamp::unscaled(g), payload);
			if seq % PER_GROUP == 0 {
				if let Some(old) = group.take() {
					let _ = old.finish();
				}
				group = Some(track.append_group(frame).expect("append group"));
			} else {
				group.as_mut().unwrap().write_frame(frame).expect("write frame");
			}
		}
	})
}

/// How the read went between two object numbers.
#[derive(Debug)]
struct Score {
	#[expect(dead_code, reason = "printed through Debug, not asserted")]
	longest_gap_ms: f64,
	lost: u64,
	duplicates: u64,
	subscriptions: u64,
}

fn score(received: &Received, from: u64, to: u64) -> Score {
	let mut lost = 0;
	let mut duplicates = 0;
	for seq in from..to {
		match received.count.get(&seq) {
			None => lost += 1,
			Some(n) => duplicates += n - 1,
		}
	}
	// The longest wait between two objects' first arrivals, in arrival order.
	let mut arrivals: Vec<f64> = received.first.range(from..to).map(|(_, at)| *at).collect();
	arrivals.sort_by(f64::total_cmp);
	let longest_gap_ms = arrivals.windows(2).map(|pair| pair[1] - pair[0]).fold(0.0, f64::max);
	Score {
		longest_gap_ms,
		lost,
		duplicates,
		subscriptions: received.subscriptions,
	}
}

/// Which client sits on the relay that drains.
#[derive(Clone, Copy, Debug)]
enum Moves {
	Publisher,
	Subscriber,
}

async fn steered_drain(mesh: &[&str], moves: Moves) -> Score {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let _ = *EPOCH;

	let a = Node::start("a", &[], mesh).await;
	let b = Node::start("b", &[a.quic], mesh).await;
	let steer = Steer::start(a.http).await;
	let received = Arc::new(Mutex::new(Received::default()));

	// The client that moves dials first, through the proxy, to A; the other goes to B.
	let (first, second) = match moves {
		Moves::Publisher => ("publisher", "subscriber"),
		Moves::Subscriber => ("subscriber", "publisher"),
	};

	let pub_origin = moq_tokio::origin::spawn();
	let route = pub_origin
		.route("r1", moq_net::origin::RouteOptions::hidden())
		.expect("broadcast");
	let track = route.broadcast().create_track("seq", None).expect("track");
	route.announce().expect("announce");
	let sub_origin = moq_tokio::origin::spawn();
	let reader = spawn_reader(sub_origin.consume(), received.clone());

	let mut connections = Vec::new();
	for (who, relay) in [(first, a.http), (second, b.http)] {
		steer.steer(relay);
		let client = match who {
			"publisher" => ws_client().with_publisher(&pub_origin),
			_ => ws_client().with_subscriber(sub_origin.clone()),
		};
		let connection = kio::clock::timeout(TIMEOUT, client.connect(steer.url()))
			.await
			.expect("connect timed out")
			.expect("connect failed");
		assert!(connection.connected(), "{who} not serving");
		connections.push(connection);
	}
	// New connections go to A again until it drains, as the balancer splits them.
	steer.steer(a.http);

	let writer = spawn_writer(track.clone());
	// A group read through A's sessions before the drain, so the move is under the read.
	kio::clock::timeout(TIMEOUT, async {
		while received.lock().unwrap().first.len() < PER_GROUP as usize {
			kio::clock::sleep(FRAME).await;
		}
	})
	.await
	.expect("the subscriber read nothing before the drain");
	let drained_at = received.lock().unwrap().first.keys().next_back().copied().unwrap();
	received.lock().unwrap().note("drain A".into());
	steer.steer(b.http);
	a.trigger.start();
	// Past the deadline, where a reader left on A's copy loses it.
	let Node { running, .. } = a;
	kio::clock::timeout(DRAIN + Duration::from_secs(2), running)
		.await
		.expect("A outlived its drain deadline")
		.expect("relay task")
		.expect("relay run");
	kio::clock::sleep(Duration::from_secs(2)).await;
	writer.abort();
	kio::clock::sleep(Duration::from_millis(200)).await;
	let sent = track.largest().map(|l| (l.group + 1) * PER_GROUP).unwrap_or(0);
	assert!(
		connections[0].connects() >= 2,
		"the {first} never left A: {} sessions",
		connections[0].connects()
	);

	let score = {
		let received = received.lock().unwrap();
		let from = received.first.keys().next().copied().expect("read nothing");
		// The last group may still be open: score up to its start.
		let to = sent.saturating_sub(PER_GROUP);
		assert!(
			from < drained_at && to > drained_at + 2 * PER_GROUP,
			"objects {from}..{to} do not span the drain at {drained_at}"
		);
		let score = score(&received, from, to);
		eprintln!("{mesh:?} {moves:?}: objects {from}..{to}: {score:?}");
		score
	};
	reader.abort();
	drop(connections);
	b.trigger.start();
	kio::clock::timeout(TIMEOUT, b.running)
		.await
		.expect("B outlived its drain")
		.expect("relay task")
		.expect("relay run");
	score
}

/// Nothing lost, none twice, on the first subscription. The longest gap is printed, not
/// bounded: on real sockets it also measures the host's scheduling. A subscription that
/// ends under the reader is what costs the gap a listener hears.
fn assert_seamless(score: &Score) {
	assert_eq!(
		score.subscriptions, 1,
		"a subscription ended under the reader: {score:?}"
	);
	assert_eq!(score.lost, 0, "{score:?}");
	assert_eq!(score.duplicates, 0, "{score:?}");
}

/// The publisher's relay drains: its subscriber, on the other relay, reads on as the
/// publisher's own broadcast replaces the copy through the draining relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_websocket_publisher_moves_without_a_gap() {
	assert_seamless(&steered_drain(MESH, Moves::Publisher).await);
}

/// The subscriber's relay drains: its session moves to the other relay and its
/// subscription continues there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_websocket_subscriber_moves_without_a_gap() {
	assert_seamless(&steered_drain(MESH, Moves::Subscriber).await);
}

/// What a relay link over moq-transport alone costs, which `cargo test -- --ignored` shows:
/// the subscription ends at the drain's deadline and the reader subscribes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "moq-transport carries no identity: link relays over moq-lite-07 (doc/bin/relay/cluster.md)"]
async fn a_websocket_publisher_moves_with_a_gap_over_moq_transport() {
	assert_seamless(&steered_drain(&["moq-transport-22"], Moves::Publisher).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "moq-transport carries no identity: link relays over moq-lite-07 (doc/bin/relay/cluster.md)"]
async fn a_websocket_subscriber_moves_with_a_gap_over_moq_transport() {
	assert_seamless(&steered_drain(&["moq-transport-22"], Moves::Subscriber).await);
}
