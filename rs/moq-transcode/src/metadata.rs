//! Mirror group timing directly from the source. Neither the video encoder (which
//! may skip or reorder pictures) nor the audio packetizer guarantees that source
//! frame ordinals survive. Only the group boundaries are known before encoding.

use crate::Error;
use crate::rung::{Media, Rung, until_wanted};
use moq_net::{broadcast, track};

pub(super) async fn rung<M: Media>(mut rung: Rung<M>, producer: track::Producer) -> Result<(), Error> {
	let demand = producer.demand();
	let mut changes = producer.clone();
	let mirror = async {
		let Some(subscription) = (tokio::select! {
			change = changes.subscription_changed() => change?,
			() = rung.ending.fired() => return Ok(()),
		}) else {
			return Ok(());
		};
		let mut source = rung
			.broadcast
			.meta(&rung.source)?
			.subscribe(subscription)
			.await?
			.ordered();
		let control = source.control();
		let copy = async {
			while let Some(mut group) = source.next_group().await? {
				let start = moq_net::Timestamp::new(group.start, rung.scale)?;
				let output = producer.append_metadata(start)?;
				// Drain even a long group so upstream can make progress under its cache budget.
				while group.next_frame().await?.is_some() {}
				match group.end() {
					Some(end) => drop(output.finish_at(end)?),
					None => drop(output.finish()?),
				}
			}
			// A bounded range ending does not declare an end for the whole track.
			source.finished().await?;
			// As for payload, finish at a group boundary. The source's last
			// frame index is not necessarily a frame index on this rung.
			drop(producer.finish()?);
			Ok(())
		};
		tokio::pin!(copy);
		loop {
			tokio::select! {
				result = &mut copy => return result,
				change = changes.subscription_changed() => match change? {
					Some(subscription) => control.update(subscription)?,
					None => return Ok(()),
				},
			}
		}
	};
	tokio::select! {
		result = mirror => result,
		_ = until_wanted(&demand, false) => Ok(()),
		() = rung.retire.fired() => Ok(()),
		() = rung.broadcast.closed() => Ok(()),
	}
}

/// The two output catalogs already have payloads. Their metadata is taken
/// directly from those tracks, including every frame's exact timestamp.
pub(super) async fn catalog(output: broadcast::Consumer, request: track::Request) -> Result<(), Error> {
	let track = output.track(request.name())?;
	let mut producer = request.accept(track.info().await?);
	let demand = producer.demand();
	let mirror = async {
		let Some(subscription) = producer.subscription_changed().await? else {
			return Ok(());
		};
		let mut source = track.subscribe(subscription).await?.ordered();
		while let Some(mut group) = source.next_group().await? {
			let Some(first) = group.read_frame().await? else {
				continue;
			};
			let mut target = producer.append_metadata(first.timestamp)?;
			target.write_timestamp(first.timestamp)?;
			while let Some(frame) = group.read_frame().await? {
				target.write_timestamp(frame.timestamp)?;
			}
			match group.end() {
				Some(end) => drop(target.finish_at(end)?),
				None => drop(target.finish()?),
			}
		}
		producer.finish_at(source.finished().await?)?;
		Ok(())
	};
	tokio::select! {
		result = mirror => result,
		_ = until_wanted(&demand, false) => Ok(()),
	}
}
