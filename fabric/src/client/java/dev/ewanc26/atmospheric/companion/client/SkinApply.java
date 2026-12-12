package dev.ewanc26.atmospheric.companion.client;

import dev.ewanc26.atmospheric.companion.protocol.ProtocolException;
import dev.ewanc26.atmospheric.companion.protocol.SkinImage;

/**
 * Validates a {@code skin.image} PNG for the local player's body texture.
 *
 * The local render step is disabled on Minecraft 26.4 (see {@link #apply}). The
 * skin profile itself (model, cape, elytra and the authoritative publish) stays
 * backend-owned and is not affected.
 */
public final class SkinApply {
	private SkinApply() {
	}

	public static void apply(byte[] png, String model) {
		try {
			SkinImage.validate(png, model);
		} catch (ProtocolException e) {
			report(SkinImage.Result.failed(e.getMessage()));
			return;
		}
		// Minecraft 26.4 replaced the DynamicTexture registration path this
		// preview used (TextureManager.register) with TextureProvider-based
		// registration. That port is not verified in game yet, so the local
		// preview is disabled on 26.4. Validation still runs so bad PNGs are
		// reported; the backend-owned skin publish is unaffected.
		report(SkinImage.Result.failed("in-game skin preview is not available on Minecraft 26.4 yet"));
	}

	private static void report(SkinImage.Result result) {
		CompanionState.setSkinStatus(result.message());
		CompanionState.status(result.message());
	}
}
