#![cfg(feature = "async")]

//! A live SUBSCRIBE over moq-transport on a relay that holds no copy of the track yet, whose
//! moq-lite-07 upstream retains the track's history: the viewer starts at the live edge, as it
//! would through a relay that already had the copy, not at the upstream's oldest group.

use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::{Timestamp, Version, cache, origin, stats, track};

use crate::support::harness::{MockConnectOptions, connect_mock, spawn};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Groups the publisher holds before the viewer joins.
const HELD: u64 = 10;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Each group's first frame: on a timed track `n` seconds in, on an untimed one unscaled.
fn frame(timed: bool, n: u64) -> Frame {
	let timestamp = match timed {
		true => Timestamp::from_millis(n * 1000).unwrap(),
		false => Timestamp::unscaled(n),
	};
	Frame::new(timestamp, format!("g{n}").into_bytes())
}

/// The mesh path where a viewer moves to a relay that holds no copy of the track: the publisher
/// on relay A over moq-transport, as relay-sdks publishes, relay C linked to A over moq-lite-07,
/// and the viewer on C over moq-transport. A reader on A took groups 0 to 9 and left, so A's copy
/// is parked holding them, and A answers C's join only after the publisher answers A again.
/// The viewer joins live and takes every group the join delivers (no max age, as relay-sdks'
/// viewers read). Before the fix, C's moq-transport publisher found no group on its new copy,
/// asked from group 0 rather than at the live edge, and C's copy passed that start up the
/// moq-lite-07 link, so A replayed every group it held, newest first, after the live one.
async fn a_live_join_on_an_empty_copy_skips_the_upstream_history(viewer_version: &str, timed: bool) {
	let transport: Version = "moq-transport-22".parse().unwrap();
	let viewer_version: Version = viewer_version.parse().unwrap();
	let case = format!("{viewer_version}, timed {timed}");
	let publisher = origin(1);
	let a = origin(2);
	let c = origin(3);
	let mut options = MockConnectOptions::new(transport);
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(a.clone());
	// A resubscribes its parked copy one round trip before it can answer C.
	options.latency = Duration::from_millis(25);
	let _publisher_a = connect_mock(options).await;
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.client_subscribe = Some(c.clone());
	options.server_publish = Some(a.consume());
	let _a_c = connect_mock(options).await;

	let broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let info = track::Info::default()
		.with_timescale(timed.then_some(moq_net::Timescale::MILLI))
		.with_max_age(None);
	let source = broadcast.broadcast().create_track("audio", info).unwrap();
	source.append_group(frame(timed, 0)).unwrap().finish().unwrap();

	// A reader on A takes groups 0 to 9 as they are written, then leaves: A's copy parks with them.
	kio::clock::timeout(TIMEOUT, async {
		let remote = a.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("A resolves the broadcast");
		let mut reader = remote.track("audio").unwrap().subscribe(live_join()).await.unwrap();
		let mut next = 1;
		loop {
			let mut group = reader.recv_group().await.unwrap().expect("a group on A");
			let first = group.read_frame().await.unwrap().expect("a frame on A");
			if first.payload[..] == *format!("g{}", HELD - 1).as_bytes() {
				break;
			}
			if next < HELD {
				source.append_group(frame(timed, next)).unwrap().finish().unwrap();
				next += 1;
			}
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{case}: A's reader never read group {}", HELD - 1));
	kio::clock::sleep(Duration::from_millis(500)).await;

	let viewer = origin(4);
	let mut options = MockConnectOptions::new(viewer_version);
	options.server_publish = Some(c.consume());
	options.client_subscribe = Some(viewer.clone());
	// What C sends the viewer: the viewer's own reader skips groups below where its join
	// started, but a relay-sdks viewer plays whatever arrives.
	let registry = stats::Registry::new(Default::default());
	options.server_stats = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
	let _c_viewer = connect_mock(options).await;

	let received = kio::clock::timeout(TIMEOUT, async {
		let remote = viewer.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the viewer resolves the broadcast");
		let mut subscriber = remote.track("audio").unwrap().subscribe(live_join()).await.unwrap();
		// A live group after the join, so the read has something past the held ones to end on.
		kio::clock::sleep(Duration::from_millis(200)).await;
		source.append_group(frame(timed, HELD)).unwrap().finish().unwrap();
		let mut received = Vec::new();
		// Every group the viewer gets until the live one, and any that follow it soon after.
		let live = format!("g{HELD}");
		while let Ok(group) = kio::clock::timeout(Duration::from_millis(500), subscriber.recv_group()).await {
			let mut group = group.unwrap().expect("a group");
			let first = group.read_frame().await.unwrap().expect("a frame");
			received.push(String::from_utf8(first.payload.to_vec()).unwrap());
		}
		assert!(
			received.contains(&live),
			"{case}: the viewer never read the live group (read {received:?})"
		);
		received
	})
	.await
	.unwrap_or_else(|_| panic!("{case}: the viewer's read never settled"));
	// The newest held group is the live join's own; every one before it is history.
	let history: Vec<_> = (0..HELD - 1).map(|n| format!("g{n}")).collect();
	let replayed: Vec<_> = received.iter().filter(|group| history.contains(group)).collect();
	assert!(
		replayed.is_empty(),
		"{case}: the live join replayed {replayed:?} (read {received:?})"
	);
	// One frame a group: the live group, and the join's own group at most.
	let frames = sent_frames(&registry);
	assert!(
		frames <= 2,
		"{case}: C sent the viewer {frames} frames (the viewer read {received:?})"
	);
}

/// The frames `registry`'s session sent as publisher.
fn sent_frames(registry: &stats::Registry) -> u64 {
	(registry.snapshot().traffic().into_iter())
		.filter(|(_, role, _)| *role == stats::Role::Publisher)
		.map(|(_, _, traffic)| traffic.frames)
		.sum()
}

/// A live join with no lag limit and no max age, as a relay-sdks viewer's plain SUBSCRIBE reads.
fn live_join() -> track::Subscription {
	track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
		min: Some(Duration::ZERO),
		max: None,
	})])
}

#[kio::test]
async fn a_live_join_on_an_empty_copy_skips_untimed_history() {
	for version in ["moq-transport-22", "moq-transport-23"] {
		a_live_join_on_an_empty_copy_skips_the_upstream_history(version, false).await;
	}
}

#[kio::test]
async fn a_live_join_on_an_empty_copy_skips_timed_history() {
	for version in ["moq-transport-22", "moq-transport-23"] {
		a_live_join_on_an_empty_copy_skips_the_upstream_history(version, true).await;
	}
}

/// The same join on a track the upstream holds nothing of yet: the SUBSCRIBE is answered while
/// the track is empty, and the viewer reads the first group once it is written.
async fn a_live_join_on_an_empty_track_is_answered_before_its_first_group(viewer_version: &str, timed: bool) {
	let viewer_version: Version = viewer_version.parse().unwrap();
	let case = format!("{viewer_version}, timed {timed}");
	let publisher = origin(1);
	let c = origin(2);
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(c.clone());
	options.latency = Duration::from_millis(25);
	let _publisher_c = connect_mock(options).await;
	let broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let info = track::Info::default()
		.with_timescale(timed.then_some(moq_net::Timescale::MILLI))
		.with_max_age(None);
	let source = broadcast.broadcast().create_track("audio", info).unwrap();

	let viewer = origin(3);
	let mut options = MockConnectOptions::new(viewer_version);
	options.server_publish = Some(c.consume());
	options.client_subscribe = Some(viewer.clone());
	let _c_viewer = connect_mock(options).await;

	kio::clock::timeout(TIMEOUT, async {
		let remote = viewer.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the viewer resolves the broadcast");
		let mut subscriber = remote.track("audio").unwrap().subscribe(live_join()).await.unwrap();
		source.append_group(frame(timed, 0)).unwrap().finish().unwrap();
		let mut group = subscriber.recv_group().await.unwrap().expect("a group");
		let first = group.read_frame().await.unwrap().expect("a frame");
		assert_eq!(&first.payload[..], b"g0", "{case}");
	})
	.await
	.unwrap_or_else(|_| panic!("{case}: the viewer's join on an empty track never read its first group"));
}

#[kio::test]
async fn a_live_join_on_an_empty_track_is_answered() {
	for version in ["moq-transport-22", "moq-transport-23"] {
		for timed in [false, true] {
			a_live_join_on_an_empty_track_is_answered_before_its_first_group(version, timed).await;
		}
	}
}
