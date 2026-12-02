//! A publisher moving from a mesh peer onto the subscriber's own relay keeps its
//! broadcast servable there.
//!
//! Two relays, A and B, mesh over moq-transport-22 on loopback TCP. A publisher on A
//! is watched by a subscriber on B, so B serves the broadcast from its mesh copy.
//! The publisher then opens a second session on B with the same broadcast while its
//! session on A stays up, as a client handing over from a draining relay does, and A
//! then drains and exits. The subscriber keeps receiving through the handover, and viewers
//! arriving during it and after A is gone are served.

use std::{collections::HashSet, time::Duration};

use moq_relay::{Relay, cluster::Peer};
use moq_tokio::moq_net;

/// Bound on anything the test waits for.
const WAIT: Duration = Duration::from_secs(10);

/// How often the publisher appends a group.
const CADENCE: Duration = Duration::from_millis(20);

/// How long the subscriber must keep receiving after each step.
const HOLD: Duration = Duration::from_secs(2);

/// The mesh dials pinned to moq-transport-22, as the fleet's relays dial each other.
const MESH: &str = "moq-transport-22";

/// The clients' version, as the fleet's Rust clients negotiate.
const CLIENT: &str = "moq-lite-06";

async fn within<T>(step: &str, fut: impl std::future::Future<Output = T>) -> T {
	tokio::time::timeout(WAIT, fut)
		.await
		.unwrap_or_else(|_| panic!("timed out: {step}"))
}

/// Run on a 32 MiB thread, as `goaway_cluster.rs` does: the multi-transport
/// client and session types make the test future large.
fn run_cluster_test<F>(fut: F)
where
	F: std::future::Future<Output = ()> + Send + 'static,
{
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.enable_all()
				.build()
				.expect("build test runtime")
				.block_on(fut);
		})
		.expect("spawn test thread")
		.join()
		.expect("test thread panicked");
}

/// A relay with a plaintext TCP listener and an open auth policy, dialing `peer`
/// over moq-transport-22 when given.
async fn relay(peer: Option<u16>) -> Relay {
	let mut config = moq_relay::Config::default();
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.auth.public = vec![moq_auth::Pattern::all()];
	config.drain_timeout = Duration::from_secs(1);
	config.connect.version = vec![MESH.parse().unwrap()];
	if let Some(port) = peer {
		config.cluster.connect = vec![Peer::new(format!("tcp://127.0.0.1:{port}/"))];
	}
	Relay::load(config).await.expect("load relay").with_signals(false)
}

/// A one-shot moq-lite-06 client over TCP.
fn client() -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.once = Some(true);
	config.version = vec![CLIENT.parse().unwrap()];
	config
		.init(Default::default())
		.expect("client init")
		.with_reconnect(false)
}

async fn connect(client: moq_tokio::Client, port: u16) -> moq_tokio::Connection {
	let url: url::Url = format!("tcp://127.0.0.1:{port}/").parse().unwrap();
	within("client connects", client.connect(url).established())
		.await
		.expect("client connect")
}

/// A viewer's own session on the relay at `port`, subscribed to `cam/seq`.
async fn view(step: &str, port: u16) -> (moq_tokio::Connection, moq_net::track::Subscriber) {
	let viewer = moq_tokio::origin::spawn();
	let session = connect(client().with_subscriber(viewer.clone()), port).await;
	let resolved = within(step, viewer.consume().routed_broadcast("cam"))
		.await
		.unwrap_or_else(|err| panic!("{step}: cam does not resolve: {err}"));
	let subscription = within(step, resolved.track("seq").unwrap().subscribe(None))
		.await
		.unwrap_or_else(|err| panic!("{step}: the subscribe failed: {err}"));
	(session, subscription)
}

/// Read groups for `hold`, each one not read before: groups come in arrival order,
/// which need not be their sequence order.
async fn keeps_receiving(step: &str, track: &mut moq_net::track::Subscriber, seen: &mut HashSet<u64>, hold: Duration) {
	let until = tokio::time::Instant::now() + hold;
	while tokio::time::Instant::now() < until {
		let group = within(step, track.recv_group())
			.await
			.unwrap_or_else(|err| panic!("{step}: the subscription failed: {err}"))
			.unwrap_or_else(|| panic!("{step}: the track ended"));
		assert!(seen.insert(group.sequence), "{step}: group {} twice", group.sequence);
	}
}

/// Read groups for `hold` like [`keeps_receiving`], but accept the subscription ending,
/// with an error or not.
async fn outlasts(step: &str, track: &mut moq_net::track::Subscriber, seen: &mut HashSet<u64>, hold: Duration) {
	let until = tokio::time::Instant::now() + hold;
	while tokio::time::Instant::now() < until {
		let group = match within(step, track.recv_group()).await {
			Ok(Some(group)) => group,
			Ok(None) => return eprintln!("{step}: the subscription ended"),
			Err(err) => return eprintln!("{step}: the subscription ended: {err}"),
		};
		assert!(seen.insert(group.sequence), "{step}: group {} twice", group.sequence);
	}
}

#[test]
fn publisher_moving_from_a_mesh_peer_to_the_subscribers_relay() {
	run_cluster_test(publisher_moving_from_a_mesh_peer_to_the_subscribers_relay_inner());
}

async fn publisher_moving_from_a_mesh_peer_to_the_subscribers_relay_inner() {
	let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

	// A listens, B dials it: one moq-transport-22 mesh session between them.
	let a = relay(None).await;
	let a_port = a.tcp_addr().expect("tcp listener").port();
	let a_trigger = a.shutdown_trigger().clone();
	let a_run = tokio::spawn(a.run());
	let b = relay(Some(a_port)).await;
	let b_port = b.tcp_addr().expect("tcp listener").port();
	let b_origin = b.cluster().origin.clone();
	let _b_run = tokio::spawn(b.run());

	// The publisher: one origin with a live track, a group every CADENCE.
	let publisher = moq_tokio::origin::spawn();
	let broadcast = publisher.create_broadcast("cam").expect("create broadcast");
	broadcast.announce(Default::default()).expect("announce");
	let track = broadcast.create_track("seq", None).expect("create track");
	let writer = tokio::spawn(async move {
		loop {
			let mut group = track.append_group().expect("append group");
			group
				.write_frame(moq_net::Timestamp::ZERO, b"frame".as_ref())
				.expect("write frame");
			group.finish().expect("finish group");
			tokio::time::sleep(CADENCE).await;
		}
	});

	let on_a = connect(client().with_publisher(&publisher), a_port).await;
	within("B learns cam over the mesh", b_origin.consume().routed("cam")).await;

	// The subscriber on B, served from B's mesh copy.
	let (_viewer, mut subscription) = view("the first viewer", b_port).await;
	let mut seen = HashSet::new();
	keeps_receiving("over the mesh", &mut subscription, &mut seen, HOLD).await;

	// The publisher hands over: a second session on B, while its session on A stays up.
	let on_b = connect(client().with_publisher(&publisher), b_port).await;
	keeps_receiving("after the publisher reached B", &mut subscription, &mut seen, HOLD).await;

	// A viewer arriving now, while B has both the mesh copy and the local publisher, is served.
	let (viewer, mut during) = view("a viewer during the handover", b_port).await;
	keeps_receiving("a viewer during the handover", &mut during, &mut HashSet::new(), HOLD).await;
	drop((viewer, during));

	// A drains and exits, as on a SIGTERM: its sessions, the publisher's old one and the
	// mesh session included, stay until the drain window closes them.
	a_trigger.start();
	within("A exits after its drain", a_run)
		.await
		.expect("relay task")
		.expect("relay run");
	drop(on_a);
	// The first subscription may end with its mesh copy rather than resume on the local
	// publisher: its client resubscribes then, which the next step requires to work.
	outlasts("after A went away", &mut subscription, &mut seen, HOLD).await;

	// A viewer arriving after A is gone is served by the local publisher.
	let (_viewer, mut fresh) = view("a viewer after A", b_port).await;
	keeps_receiving("a viewer after A", &mut fresh, &mut HashSet::new(), HOLD).await;

	drop(on_b);
	writer.abort();
}
