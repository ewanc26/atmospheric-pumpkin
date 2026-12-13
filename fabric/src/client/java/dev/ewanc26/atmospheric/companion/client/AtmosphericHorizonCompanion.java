package dev.ewanc26.atmospheric.companion.client;

import net.fabricmc.api.ClientModInitializer;
import net.fabricmc.fabric.api.client.networking.v1.ClientPlayConnectionEvents;

/** Client entrypoint for Atmospheric Horizon Companion. */
public final class AtmosphericHorizonCompanion implements ClientModInitializer {
	@Override
	public void onInitializeClient() {
		CompanionNetwork.register();
		CompanionHud.register();
		CompanionKeys.register();

		ClientPlayConnectionEvents.JOIN.register((handler, sender, client) -> CompanionNetwork.registerReceiver());

		ClientPlayConnectionEvents.DISCONNECT.register((handler, client) -> {
			CompanionNetwork.resetReassembly();
			CompanionState.clearSession();
		});
	}
}
