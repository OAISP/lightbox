/**
 * lightbox for pi: sends media in the agent's replies to the lightbox review pane,
 * and hands the user's review feedback to the agent on its next turn.
 *
 * Install: `lightbox setup`, or copy to ~/.pi/agent/extensions/lightbox.ts and add
 * the instructions from `lightbox setup --print` to ~/.pi/agent/AGENTS.md.
 */

import { spawn } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const BIN = process.env.LIGHTBOX_BIN ?? "lightbox";

/** Runs `lightbox hook <host>` with JSON on stdin; resolves its stdout, or "" on any failure. */
function hook(host: string, payload: object, cwd: string): Promise<string> {
	return new Promise((resolve) => {
		const child = spawn(BIN, ["hook", host], { cwd, stdio: ["pipe", "pipe", "ignore"] });
		let out = "";
		const timer = setTimeout(() => child.kill(), 5000);
		child.stdout.on("data", (chunk) => (out += chunk));
		child.on("error", () => resolve(""));
		child.on("close", () => {
			clearTimeout(timer);
			resolve(out.trim());
		});
		child.stdin.on("error", () => {});
		child.stdin.end(JSON.stringify(payload));
	});
}

export default function (pi: ExtensionAPI) {
	let reply: string[] = [];

	// The user is at this tab now: lightbox may open its pane here, and returns pending feedback.
	pi.on("before_agent_start", async (event, ctx) => {
		if (event.messageType !== "user") return;
		const feedback = await hook("prompt", { cwd: ctx.cwd }, ctx.cwd);
		if (feedback) return { message: { customType: "lightbox", content: feedback, display: true } };
	});

	// A user turn can span several runs (retries, compaction, follow-ups), so text is
	// collected per run and sent once pi settles and won't continue on its own.
	pi.on("agent_end", (event) => {
		for (const message of event.messages) {
			if (message.role !== "assistant") continue;
			for (const block of message.content) {
				if (block.type === "text") reply.push(block.text);
			}
		}
	});

	pi.on("agent_settled", (event, ctx) => {
		const text = reply.join("\n");
		reply = [];
		if (event.aborted || !/```review|!\[|<speak/.test(text)) return;
		void hook("pi", { cwd: ctx.cwd, last_assistant_message: text }, ctx.cwd);
	});
}
