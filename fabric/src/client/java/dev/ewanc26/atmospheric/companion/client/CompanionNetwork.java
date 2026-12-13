package dev.ewanc26.atmospheric.companion.client;

import java.util.List;

import dev.ewanc26.atmospheric.companion.protocol.Envelope;
import dev.ewanc26.atmospheric.companion.protocol.EnvelopeCodec;
import dev.ewanc26.atmospheric.companion.protocol.MessageReassembler;
import dev.ewanc26.atmospheric.companion.protocol.ProtocolException;
import net.fabricmc.fabric.api.client.networking.v1.ClientPlayNetworking;
import net.fabricmc.fabric.api.networking.v1.PayloadTypeRegistry;

/** Registers atmospheric:play and sends/receives chunked JSON message envelopes. */
public final class CompanionNetwork {
	private static final MessageReassembler REASSEMBLER = new MessageReassembler();

	private CompanionNetwork() {
	}

	public static void register() {
		PayloadTypeRegistry.clientboundPlay().register(CompanionPayload.TYPE, CompanionPayload.CODEC);
		PayloadTypeRegistry.serverboundPlay().register(CompanionPayload.TYPE, CompanionPayload.CODEC);
	}

	/**
	 * Registers the receiver. Fabric rejects receiver registration outside a game
	 * (26.4 throws "Cannot register receiver while not in game"), so this runs on
	 * join rather than at client init.
	 */
	public static void registerReceiver() {
		ClientPlayNetworking.registerReceiver(CompanionPayload.TYPE, ServerEventHandler::handle);
	}

	public static boolean canSend() {
		return ClientPlayNetworking.canSend(CompanionPayload.TYPE);
	}

	public static void purgeExpired(long nowMs) {
		REASSEMBLER.purgeExpired(nowMs);
	}

	public static void resetReassembly() {
		REASSEMBLER.clear();
	}

	/**
	 * Sends a client JSON command. The JSON already contains the full u64 request id; the
	 * envelope carries its low 32 bits, as specified by the shared protocol.
	 */
	public static void sendJson(String json) {
		if (!canSend()) {
			CompanionState.status("Bridge channel unavailable on this server");
			return;
		}

		try {
			byte[] payload = EnvelopeCodec.utf8(json);
			if (payload.length > EnvelopeCodec.MAX_MESSAGE_BYTES) {
				CompanionState.status("Message too large to send");
				return;
			}
			List<byte[]> chunks = EnvelopeCodec.chunks(payload);
			if (chunks.size() > EnvelopeCodec.MAX_CHUNKS) {
				CompanionState.status("Message has too many chunks");
				return;
			}

			long id = CompanionState.nextId() & 0xFFFF_FFFFL;
			for (int index = 0; index < chunks.size(); index++) {
				byte[] wire = EnvelopeCodec.encode(
						EnvelopeCodec.KIND_CLIENT, id, chunks.size(), index, chunks.get(index));
				ClientPlayNetworking.send(new CompanionPayload(wire));
			}
		} catch (ProtocolException e) {
			CompanionState.status("Could not encode bridge message");
		}
	}

	static byte[] offer(byte[] wire, long nowMs) throws ProtocolException {
		try {
			Envelope envelope = EnvelopeCodec.decode(wire);
			if (envelope.kind() != EnvelopeCodec.KIND_SERVER) {
				throw new ProtocolException("Expected a server event envelope");
			}
			return REASSEMBLER.offer(envelope, nowMs);
		} catch (ProtocolException e) {
			// Any malformed chunk invalidates all in-flight assemblies.
			REASSEMBLER.clear();
			throw e;
		}
	}
}
