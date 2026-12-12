package dev.ewanc26.atmospheric.companion.client;

import java.util.List;

import net.fabricmc.fabric.api.client.rendering.v1.hud.HudElementRegistry;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.resources.Identifier;

/** Small bottom-left status line stack, capped at three lines with an 8 second TTL. */
public final class CompanionHud {
	private CompanionHud() {
	}

	public static void register() {
		HudElementRegistry.addLast(
				Identifier.fromNamespaceAndPath("atmospheric-horizon-companion", "status"),
				CompanionHud::extract);
	}

	private static void extract(GuiGraphicsExtractor graphics) {
		Minecraft client = Minecraft.getInstance();
		if (client.player == null) {
			return;
		}
		List<String> lines = CompanionState.visibleLines(System.currentTimeMillis());
		if (lines.isEmpty()) {
			return;
		}

		Font font = client.font;
		int width = 0;
		for (String line : lines) {
			width = Math.max(width, font.width(line));
		}

		int x = 8;
		int y = graphics.guiHeight() - 18 - (lines.size() - 1) * 11;
		graphics.fill(x - 3, y - 3, x + width + 4, y + lines.size() * 11 + 1, 0x80000000);
		for (int i = 0; i < lines.size(); i++) {
			graphics.text(font, lines.get(i), x, y + i * 11, 0xFFFFFFFF);
		}
	}
}
