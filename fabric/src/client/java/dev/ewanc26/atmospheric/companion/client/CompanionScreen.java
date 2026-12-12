package dev.ewanc26.atmospheric.companion.client;

import java.awt.Desktop;
import java.io.IOException;
import java.net.URI;

import dev.ewanc26.atmospheric.companion.protocol.ProtocolJson;
import net.minecraft.client.gui.components.Button;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.network.chat.Component;

/**
 * Simple per-player session UX. This screen stores no ATProto credentials and no bridge URL/token.
 * The authorization URL is only opened or copied on explicit button press; it is never displayed.
 */
public final class CompanionScreen extends Screen {
	private static boolean open;

	private EditBox handleBox;

	public CompanionScreen() {
		super(Component.literal("Atmospheric Horizon Companion"));
	}

	public static boolean isOpen() {
		return open;
	}

	@Override
	protected void init() {
		open = true;
		int x = this.width / 2 - 140;
		int y = this.height / 2 - 70;

		handleBox = new EditBox(this.font, x, y, 280, 20, Component.literal("Bluesky handle"));
		handleBox.setMaxLength(256);
		handleBox.setValue(CompanionState.handle());
		handleBox.setResponder(CompanionState::setHandle);
		addRenderableWidget(handleBox);

		addRenderableWidget(Button.builder(Component.literal("Login"), button -> login())
				.bounds(x, y + 30, 90, 20)
				.build());
		addRenderableWidget(Button.builder(Component.literal("Status"), button -> requestStatus())
				.bounds(x + 95, y + 30, 90, 20)
				.build());
		addRenderableWidget(Button.builder(Component.literal("Logout"), button -> logout())
				.bounds(x + 190, y + 30, 90, 20)
				.build());

		addRenderableWidget(Button.builder(Component.literal("Open authorize link"), button -> openAuthorize())
				.bounds(x, y + 60, 138, 20)
				.build());
		addRenderableWidget(Button.builder(Component.literal("Copy authorize link"), button -> copyAuthorize())
				.bounds(x + 142, y + 60, 138, 20)
				.build());

		addRenderableWidget(Button.builder(Component.literal("Fetch player data"), button -> fetchPlayerData())
				.bounds(x, y + 90, 138, 20)
				.build());
		addRenderableWidget(Button.builder(Component.literal("Close"), button -> onClose())
				.bounds(x + 142, y + 90, 138, 20)
				.build());
	}

	@Override
	public void removed() {
		open = false;
		super.removed();
	}

	@Override
	public void extractRenderState(GuiGraphicsExtractor graphics) {
		super.extractRenderState(graphics);
		int x = this.width / 2 - 140;
		int y = this.height / 2 - 70;
		graphics.text(this.font, "Bluesky handle", x, y - 12, 0xFFFFFFFF, false);
		String hint = CompanionState.pendingAuthorizeUrl() == null
				? "Authorize link appears when the server requests it."
				: "Authorize link ready. Open or copy it; the URL is not shown here.";
		graphics.text(this.font, hint, x, y + 120, 0xFFAAAAAA, false);
		graphics.text(this.font, "Skin: " + CompanionState.skinStatus(), x, y + 134, 0xFFAAAAAA, false);
	}

	private void login() {
		String handle = CompanionState.handle().trim();
		if (handle.isEmpty()) {
			CompanionState.status("Enter a Bluesky handle first");
			return;
		}
		CompanionNetwork.sendJson(ProtocolJson.sessionStart(CompanionState.nextId(), handle));
		CompanionState.status("Session login requested");
	}

	private void requestStatus() {
		CompanionNetwork.sendJson(ProtocolJson.sessionStatus(CompanionState.nextId()));
		CompanionState.status("Session status requested");
	}

	private void fetchPlayerData() {
		CompanionNetwork.sendJson(ProtocolJson.playerdataFetch(CompanionState.nextId()));
		CompanionState.status("Player data fetch requested");
	}

	private void logout() {
		CompanionNetwork.sendJson(ProtocolJson.sessionLogout(CompanionState.nextId()));
		CompanionState.clearPendingAuthorizeUrl();
		CompanionState.status("Session logout requested");
	}

	private void openAuthorize() {
		String url = CompanionState.pendingAuthorizeUrl();
		if (url == null) {
			CompanionState.status("No authorization link is pending");
			return;
		}
		// SECURITY: open the URL in the system browser; do not log, display or paste it in chat.
		try {
			if (Desktop.isDesktopSupported() && Desktop.getDesktop().isSupported(Desktop.Action.BROWSE)) {
				Desktop.getDesktop().browse(URI.create(url));
				CompanionState.status("Opened authorization link in browser");
				return;
			}
		} catch (RuntimeException | IOException ignored) {
			// Fall back to the clipboard; it is better than displaying the URL.
		}
		copyAuthorize();
	}

	private void copyAuthorize() {
		String url = CompanionState.pendingAuthorizeUrl();
		if (url == null) {
			CompanionState.status("No authorization link is pending");
			return;
		}
		// SECURITY: copy the URL to the requesting player's clipboard only. Never show it.
		if (minecraft != null && minecraft.keyboardHandler != null) {
			minecraft.keyboardHandler.setClipboard(url);
			CompanionState.status("Authorization link copied to clipboard");
		} else {
			CompanionState.status("Could not copy authorization link");
		}
	}
}
