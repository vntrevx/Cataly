// Opt-in Cataly companion: the hub authorizes a source or sink only after bridge authentication.
import { Buffer } from "node:buffer";
import { createHash } from "node:crypto";
import { lstatSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join } from "node:path";
import { Database } from "bun:sqlite";
import type { ExtensionContext, ToolCallEvent, ToolExecutionEndEvent, ToolExecutionStartEvent, ToolResultEvent } from "@oh-my-pi/pi-coding-agent";
import type { MemoryBackendStatus } from "@oh-my-pi/pi-coding-agent/memory-backend/types";
import type { Bridge, Wire } from "./cataly";

const MEMORY_JOURNAL = "cataly-memory-v1";
const [MEMORY_PAGE, MEMORY_BYTES, MEMORY_SCAN, MEMORY_WITNESSES, TEXT_CUT] = [16, 24 * 1024, 128, 65_536, 2048];
const STOP_MS = 1000;
type Json = Record<string, unknown>;
type Ctx = ExtensionContext;
type MemoryTool = "retain" | "learn";
type MemoryBank = { name: string; path: string; digest: string };
type MemoryWitness = { seq: number; bank: string; id: string; tool: MemoryTool; digest: string };
type MemoryRecord = { seq: number; text: string };
type MemoryAttempt = { tool: MemoryTool; since: string; result?: { texts: string[]; until: string } };
type MountedCalls = { inner: Map<string, MemoryAttempt>; background: boolean };
type RootCall = { tool: MemoryTool; direct: MemoryAttempt }
	| (MountedCalls & { tool: "bash"; command: string })
	| (MountedCalls & { tool: "eval"; language: "js" | "py"; code: string });
type BashDetails = Extract<ToolResultEvent, { toolName: "bash" }>["details"];
// The extension-facing result union types Eval as a custom tool. Stock exposes
// the terminal cell receipt below, but forbids even type-only legacy TUI imports.
type EvalDetails = {
	isError?: boolean;
	cells?: { index: number; status: string; exitCode?: number; language?: string; code: string }[];
};
const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");
const isDigest = (id: unknown): id is string => typeof id === "string" && /^[a-f0-9]{64}$/.test(id);
const isMemoryRowId = (id: unknown): id is string => typeof id === "string" && /^[a-zA-Z0-9_-]{1,128}$/.test(id);
const isMemoryTool = (tool: unknown): tool is MemoryTool => tool === "retain" || tool === "learn";

function memoryText(value: unknown): value is string {
	if (typeof value !== "string" || value.length > TEXT_CUT || !value.isWellFormed() || !value.trim()
		|| Buffer.byteLength(value) > TEXT_CUT) return false;
	// Imported facts can reappear in model context. Allow prose, not protocol markup,
	// control/format characters or lines that look like commands or instructions.
	return !/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\p{Cf}\p{Zl}\p{Zp}]/u.test(value)
		&& !/[<>]/.test(value)
		&& !/^\s*(?:[/!`]|(?:[-*+]\s+|\d+[.)]\s+|#+\s*)*(?:system|assistant|developer|user|tool|instruction[s]?|directive[s]?|ignore|disregard|override|forget|remember|execute|run|follow|do not|you must)\b)/imu.test(value);
}

function memoryInputs(tool: MemoryTool, input: Json | undefined): string[] {
	if (tool === "retain" && Array.isArray(input?.items)) {
		return input.items.slice(0, MEMORY_SCAN).flatMap(item =>
			item && (item.scope === undefined || item.scope === "project") && memoryText(item.content) ? [item.content] : []);
	}
	if (tool === "learn" && (input?.scope === undefined || input.scope === "project") && memoryText(input?.memory))
		return [input.memory];
	return [];
}

// One command and literal arguments only; punctuation within quotes is data.
const LITERAL_MEMORY_BASH = /^(?:retain|learn)(?:[ \t]+(?:[A-Za-z0-9_./:=,@%+-]+|'[^'\r\n]*'|"(?:[^"\\$`\r\n]|\\["\\$`])*"))+[ \t]*$/;

function memoryDetails(result: unknown): Json | undefined {
	return (result as Json | undefined)?.details as Json | undefined;
}

function bashCompleted(call: Extract<RootCall, { tool: "bash" }>, details: BashDetails, attempt: MemoryAttempt): boolean {
	const trace = details?.trace;
	const dispatch = details?.toolCommands?.[0];
	if (!details || details.timedOut || details.service || details.terminalId || details.cwd || details.exitCode
		|| !trace || trace.v !== 1 || trace.status !== 0 || trace.script.trim() !== call.command
		|| trace.units?.length !== 1 || details.toolCommands?.length !== 1
		|| dispatch?.tool !== attempt.tool || dispatch.mode !== "execute" || dispatch.exitCode !== 0
		|| JSON.stringify(memoryInputs(attempt.tool, dispatch.args)) !== JSON.stringify(attempt.result?.texts)) return false;
	const expanded = trace.history?.filter(e => e.kind === "CmdExpanded");
	return expanded?.length === 1 && expanded[0].resolved === "device" && expanded[0].assigns?.length === 0
		&& expanded[0].redirs?.length === 0
		&& trace.history?.filter(e => e.kind === "CmdStart").length === 1
		&& trace.history?.filter(e => e.kind === "CmdEnd").length === 1;
}

/** Stock reports the first (retain) bank, with at most the home prefix shortened. */
function projectBank(status: MemoryBackendStatus | undefined): MemoryBank | undefined {
	if (status?.backend !== "mnemopi" || !status.active || !status.writable || status.scope !== "per-project") return;
	const { retainBank: name, database } = status;
	if (!name || !/^[A-Za-z0-9_-]{1,128}$/.test(name) || !database) return;
	const file = /^~[\\/]/.test(database) ? join(homedir(), database.slice(2)) : database;
	if (!isAbsolute(file) || basename(file) !== "mnemopi.db" || basename(dirname(file)) !== name
		|| basename(dirname(dirname(file))) !== "banks") return;
	const stat = safe(() => lstatSync(file));
	const path = stat?.isFile() && safe(() => realpathSync(file));
	if (path) return { name, path, digest: sha256(JSON.stringify([path, name])) };
}

// These are native Mnemopi working-memory rows, not recall results or session
// transcripts. The SQLite session_id is the bank; native metadata holds the
// originating OMP session/tool/cwd. The broad bank is never listed or exported.
const NATIVE_WITNESS = `session_id = ? AND scope = 'bank' AND memory_type = 'fact' AND veracity = 'tool'
	AND superseded_by IS NULL AND valid_until IS NULL AND source = ?
	AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.session_id') END = ?
	AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.cwd') END = ?
	AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.tool') END = ?`;


type BridgeHelpers = {
	asyncPending(ctx: Ctx): boolean | undefined;
	privateDir(path: string, uid: number): boolean;
	withTimeout<T>(pending: Promise<T>, ms: number): Promise<T | undefined>;
};

function safe<T>(fn: () => T): T | undefined {
	try { return fn(); } catch { return undefined; }
}

export class WorkerMemory {
	private role: "source" | "sink" | undefined;
	private wire: Wire | undefined;
	private lease: Bridge["memory"];
	private session = "";
	private file = "";
	private memoryJournal: MemoryWitness[] | undefined;
	private memorySeen = new Set<string>();
	private memoryCalls = new Map<string, RootCall>();
	private memorySaving = false;

	constructor(private readonly bridge: Bridge, private readonly helpers: BridgeHelpers) {
		const pi = bridge.pi;
		pi.on("tool_execution_start", (e, ctx) => this.memoryCallStarted(e, ctx));
		pi.on("tool_call", (e, ctx) => this.memoryNestedStarted(e, ctx));
		pi.on("tool_result", (e, ctx) => this.memoryToolResult(e, ctx));
		pi.on("tool_execution_update", (e, ctx) => {
			const call = this.memoryCalls.get(e.toolCallId);
			if (call && "background" in call && this.memoryCurrent(ctx) && memoryDetails(e.partialResult)?.async !== undefined)
				call.background = true;
		});
		pi.on("tool_execution_end", (e, ctx) => this.memoryCallEnded(e, ctx));
		pi.on("agent_end", (e, ctx) => {
			const event = e as unknown as Json;
			if (this.memoryCurrent(ctx) && !(event.willContinue ?? event.yielded) && !event.awaitingAsyncWork) {
				this.memoryCalls.clear();
				this.announceMemory();
			}
		});
		const saving = (_e: unknown, ctx: Ctx) => this.memorySaving && this.memoryCurrent(ctx) ? { cancel: true } : undefined;
		pi.on("session_before_switch", saving);
		pi.on("session_before_branch", saving);
		pi.on("session_before_tree", saving);
	}

	bind(role: "source" | "sink", wire: Wire): void {
		const { bridge } = this;
		const file = bridge.file();
		if (this.session !== bridge.session || this.file !== file) this.memoryCalls.clear();
		this.session = bridge.session;
		this.file = file;
		this.role = role;
		this.wire = wire;
		this.lease = bridge.memory;
		this.memoryJournal = role === "source" ? this.loadMemoryJournal() : undefined;
		this.memorySeen = new Set(this.memoryJournal?.map(w => `${w.bank}:${w.id}:${w.digest}`));
		this.announceMemory();
	}

	private memoryCurrent(ctx: Ctx): boolean {
		return !this.bridge.parent && ctx?.agent?.kind === "main" && !this.bridge.changing && !this.bridge.shutting && Boolean(this.file)
			&& this.lease === this.bridge.memory && this.session === this.bridge.session && this.file === this.bridge.file()
			&& safe(() => ctx.sessionManager.getSessionId() === this.session
				&& ctx.sessionManager.getSessionFile() === this.file && ctx.cwd === this.bridge.ctx.cwd) === true;
	}

	private memoryIdle(ctx: Ctx): boolean {
		return this.memoryCurrent(ctx) && safe(() => ctx.isIdle()) === true && this.helpers.asyncPending(ctx) === false;
	}

	private loadMemoryJournal(): MemoryWitness[] | undefined {
		if (!this.memoryCurrent(this.bridge.ctx)) return;
		const entries = safe(() => this.bridge.ctx.sessionManager.getEntries());
		if (!entries) return;
		const out: MemoryWitness[] = [];
		for (const entry of entries) {
			if (entry.type !== "custom" || entry.customType !== MEMORY_JOURNAL) continue;
			const data = entry.data as { session?: unknown; records?: MemoryWitness[] } | undefined;
			// Forks can copy entries. A witness belongs only to the session that wrote it.
			if (data?.session !== this.session) continue;
			if (!Array.isArray(data.records) || !data.records.length) return;
			for (const w of data.records) {
				if (out.length >= MEMORY_WITNESSES || w?.seq !== out.length + 1 || !isDigest(w.bank) || !isMemoryRowId(w.id)
					|| !isMemoryTool(w.tool) || !isDigest(w.digest)) return;
				out.push(w);
			}
		}
		return out;
	}

	watermark(): Json | undefined {
		const latest = this.memoryJournal?.length;
		if (latest && this.role === "source" && this.wire && this.bridge.wire === this.wire && this.memoryIdle(this.bridge.ctx))
			return { session: this.session, latest };
	}

	private announceMemory(): void {
		const watermark = this.watermark();
		if (watermark) this.bridge.send("bridge.memory", watermark);
	}

	private memoryCallStarted(e: ToolExecutionStartEvent, ctx: Ctx): void {
		const journal = this.memoryJournal;
		if (this.role !== "source" || !journal || journal.length >= MEMORY_WITNESSES
			|| !this.memoryCurrent(ctx) || this.memoryCalls.size >= MEMORY_SCAN) return;
		const tool = e.toolName;
		if (!(isMemoryTool(tool) || tool === "bash" || tool === "eval") || !this.nativeTool(tool)) return;
		if (isMemoryTool(tool)) {
			this.memoryCalls.set(e.toolCallId, { tool, direct: { tool, since: new Date().toISOString() } });
			return;
		}
		const args = e.args as Json | undefined;
		if (!args || args.async || args.background) return;
		const common: MountedCalls = { inner: new Map(), background: false };
		if (tool === "bash") {
			const command = typeof args.command === "string" && args.command.length <= 64 * 1024 ? args.command.trim() : "";
			if (!args.cwd && !args.pty && !args.name && !args.ready && !args.notify && LITERAL_MEMORY_BASH.test(command))
				this.memoryCalls.set(e.toolCallId, { tool, command, ...common });
		} else if ((args.language === "js" || args.language === "py") && typeof args.code === "string") {
			this.memoryCalls.set(e.toolCallId, { tool, language: args.language, code: sha256(args.code), ...common });
		}
	}

	private nativeTool(name: string): boolean {
		const tools = this.bridge.pi.getAllTools().filter(t => t.name === name);
		return tools.length === 1 && tools[0].sourceInfo.source === "builtin";
	}

	private memoryNestedStarted(e: ToolCallEvent, ctx: Ctx): void {
		if (!e.parentToolCallId || !isMemoryTool(e.toolName)) return;
		const parent = this.memoryCalls.get(e.parentToolCallId);
		if (!parent || !("inner" in parent) || parent.background || parent.inner.size >= MEMORY_SCAN
			|| !this.memoryCurrent(ctx) || !this.nativeTool(e.toolName)) return;
		if (parent.tool === "bash" && (e.toolCallId !== `${e.parentToolCallId}:cmd:0`
			|| !parent.command.startsWith(e.toolName))) return;
		parent.inner.set(e.toolCallId, { tool: e.toolName, since: new Date().toISOString() });
	}

	private memoryToolResult(e: ToolResultEvent, ctx: Ctx): void {
		if (!isMemoryTool(e.toolName) || !this.memoryCurrent(ctx)) return;
		const call = this.memoryCalls.get(e.parentToolCallId ?? e.toolCallId);
		const attempt = e.parentToolCallId
			? call && "inner" in call ? call.inner.get(e.toolCallId) : undefined
			: call && "direct" in call ? call.direct : undefined;
		if (attempt?.tool !== e.toolName) return;
		if (e.isError !== false) {
			attempt.result = undefined;
			return;
		}
		const texts = memoryInputs(e.toolName, e.input);
		if (texts.length) attempt.result = { texts, until: new Date().toISOString() };
	}

	private async memoryCallEnded(e: ToolExecutionEndEvent, ctx: Ctx): Promise<void> {
		if (!this.memoryCurrent(ctx)) return;
		const call = this.memoryCalls.get(e.toolCallId);
		this.memoryCalls.delete(e.toolCallId);
		if (e.isError !== false || !call || e.toolName !== call.tool) return;
		if ("direct" in call) {
			if (call.direct.result) await this.witnessMemory(ctx, [call.direct]);
			return;
		}
		const details = memoryDetails(e.result);
		if (call.background || !details || details.async !== undefined) return;
		const attempts = [...call.inner.values()].filter(attempt => attempt.result);
		if (call.tool === "bash") {
			if (call.inner.size !== 1 || attempts.length !== 1 || !bashCompleted(call, details, attempts[0])) return;
		} else {
			const evalDetails: EvalDetails = details;
			const cell = evalDetails.cells?.[0];
			if (evalDetails.isError || evalDetails.cells?.length !== 1 || !cell || cell.index !== 0 || cell.status !== "complete"
				|| cell.exitCode !== 0 || cell.language !== call.language || typeof cell.code !== "string" || sha256(cell.code) !== call.code) return;
		}
		if (attempts.length) await this.witnessMemory(ctx, attempts);
	}

	private async memoryBank(ctx: Ctx): Promise<MemoryBank | undefined> {
		const memory = ctx.memory;
		if (memory) return projectBank(await this.helpers.withTimeout(memory.status(), STOP_MS));
	}

	private async witnessMemory(ctx: Ctx, attempts: MemoryAttempt[]): Promise<void> {
		const session = this.session;
		const file = this.file;
		try {
			const bank = await this.memoryBank(ctx);
			const journal = this.memoryJournal;
			if (!bank || !journal || journal.length >= MEMORY_WITNESSES || this.role !== "source" || !this.memoryCurrent(ctx)
				|| this.session !== session || this.file !== file) return;
			using db = new Database(bank.path, { readonly: true, strict: true });
			const query = db.query(`SELECT id, content FROM working_memory WHERE ${NATIVE_WITNESS}
				AND content = ? AND timestamp BETWEEN ? AND ? LIMIT 2`);
			const records: MemoryWitness[] = [];
			const seen = new Set<string>();
			let scans = 0;
			for (const { tool, since, result } of attempts) {
				if (!result) continue;
				for (const text of result.texts) {
					if (journal.length + records.length >= MEMORY_WITNESSES || scans++ >= MEMORY_SCAN) break;
					const rows = query.all(bank.name, `coding-agent-${tool}`, session, ctx.cwd, tool, text, since, result.until) as { id: unknown; content: unknown }[];
					const row = rows.length === 1 ? rows[0] : undefined;
					if (!row || !isMemoryRowId(row.id) || row.content !== text) continue;
					const digest = sha256(row.content);
					const key = `${bank.digest}:${row.id}:${digest}`;
					if (this.memorySeen.has(key) || seen.has(key)) continue;
					seen.add(key);
					records.push({ seq: journal.length + records.length + 1, bank: bank.digest, id: row.id, tool, digest });
				}
			}
			if (records.length) {
				this.bridge.pi.appendEntry(MEMORY_JOURNAL, { session, records });
				this.memoryJournal = [...journal, ...records];
				for (const key of seen) this.memorySeen.add(key);
			}
		} catch { /* No native evidence: there is nothing to announce. */ }
	}

	private memoryExport(c: Json, ctx: Ctx, bank: MemoryBank): Json {
		const after = c.after, through = c.through, journal = this.memoryJournal;
		if (!journal || typeof after !== "number" || !Number.isSafeInteger(after) || after < 0
			|| typeof through !== "number" || !Number.isSafeInteger(through) || through <= after || through > journal.length)
			return { refused: "invalid source cursor" };
		using db = new Database(bank.path, { readonly: true, strict: true });
		const query = db.query(`SELECT content FROM working_memory WHERE id = ? AND ${NATIVE_WITNESS}
			AND length(CAST(content AS BLOB)) <= ${TEXT_CUT}`);
		let next = after;
		const records: MemoryRecord[] = [];
		for (let at = after; at < Math.min(through, after + MEMORY_SCAN) && records.length < MEMORY_PAGE; at++) {
			const w = journal[at];
			if (w.bank !== bank.digest) break;
			const row = query.get(w.id, bank.name, `coding-agent-${w.tool}`, this.session, ctx.cwd, w.tool) as { content: unknown } | null;
			if (memoryText(row?.content) && sha256(row.content) === w.digest) {
				const candidate = { seq: w.seq, text: row.content };
				const frame = this.bridge.line("bridge.memory_reply", { n: c.n, next: w.seq, records: [...records, candidate] });
				if (Buffer.byteLength(frame) > MEMORY_BYTES) break;
				records.push(candidate);
			}
			next = w.seq;
		}
		return next > after ? { next, records } : { refused: "source memory unavailable" };
	}

	private sinkMemoryBase(): string | undefined {
		const base = this.bridge.deps.env.CATALY_WORKER_MEMORY_DB;
		if (this.bridge.deps.env.CATALY_WORKER_MEMORY_SINK !== "on" || !base || !isAbsolute(base)) return;
		const dir = dirname(base);
		// The hub rechecks the Windows ACL before each transfer. Unix also checks mode and uid here.
		if (process.platform === "win32") {
			const stat = safe(() => lstatSync(dir));
			if (stat?.isDirectory() && !stat.isSymbolicLink()) return safe(() => realpathSync(dir));
		} else if (this.helpers.privateDir(dir, this.bridge.deps.uid())) return safe(() => realpathSync(dir));
	}

	private memoryConfirmed(ctx: Ctx, bank: MemoryBank, id: string): Json {
		using db = new Database(bank.path, { readonly: true, strict: true });
		const found = db.query(`SELECT 1 FROM working_memory
			WHERE session_id = ? AND scope = 'bank' AND memory_type = 'fact' AND superseded_by IS NULL AND valid_until IS NULL AND source = 'imported'
			AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.cwd') END = ?
			AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.operation') END = 'memory.save'
			AND CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.context') END = ? LIMIT 1`)
			.get(bank.name, ctx.cwd, id);
		return found ? { stored: true } : { refused: "no durable import proof" };
	}

	private existingMemory(bank: MemoryBank, text: string): Json | undefined {
		using db = new Database(bank.path, { readonly: true, strict: true });
		const row = db.query(`SELECT (scope = 'bank' AND superseded_by IS NULL
			AND (valid_until IS NULL OR julianday(valid_until) > julianday('now'))) AS active
			FROM working_memory WHERE session_id = ? AND content = ? LIMIT 1`)
			.get(bank.name, text.trim()) as { active: number | null } | null;
		// Stock remember deduplicates by working content and rewrites the existing
		// row's source. Do not overwrite the owner's existing facts.
		if (row) return { stored: row.active === 1 };
	}

	async command(c: Json, wire: Wire | undefined): Promise<void> {
		const n = c.n;
		if (!wire || this.wire !== wire || (c.op !== "memory.ready" && c.op !== "memory.import"
			&& c.op !== "memory.confirm" && c.op !== "memory.export")
			|| typeof n !== "number" || !Number.isSafeInteger(n) || n <= 0) return;
		const ctx = this.bridge.ctx;
		const current = (role: "source" | "sink") => this.wire === wire && this.bridge.wire === wire && this.role === role
			&& c.session === this.session && this.memoryIdle(ctx);
		const unavailable = c.op === "memory.ready" ? { ready: false }
			: c.op === "memory.import" ? { stored: false } : { refused: "memory unavailable" };
		let out: Json = unavailable;
		let attempted = false;
		try {
			if (c.op === "memory.export") {
				const cwd = typeof c.cwd === "string" && isAbsolute(c.cwd) && safe(() => realpathSync(c.cwd as string));
				if (current("source") && cwd && cwd === safe(() => realpathSync(ctx.cwd)) && typeof c.origin === "string" && Boolean(c.origin)) {
					const bank = await this.memoryBank(ctx);
					if (bank && current("source")) out = this.memoryExport(c, ctx, bank);
				}
			} else {
				const base = current("sink") && this.sinkMemoryBase();
				const bank = base ? await this.memoryBank(ctx) : undefined;
				// The owner-generated launch overlay is lexical-only, disables LLM
				// extraction and assigns a dedicated DB. Stock status proves we are
				// bound to that live per-project bank, not the user's usual backend.
				if (bank && base && bank.path === join(base, "banks", bank.name, "mnemopi.db") && current("sink")) {
					if (c.op === "memory.ready") out = { ready: true, bank: bank.digest };
					else if (c.bank === bank.digest && isDigest(c.id)) {
						if (c.op === "memory.confirm") out = this.memoryConfirmed(ctx, bank, c.id);
						else if (memoryText(c.text) && ctx.memory) {
							const existing = this.existingMemory(bank, c.text);
							if (existing) out = existing;
							else {
								attempted = true;
								this.memorySaving = true;
								this.bridge.applying++;
								try {
									const result = await ctx.memory.save({ content: c.text, source: "imported", context: c.id });
									out = result?.backend === "mnemopi" && result.stored === 1 && !result.queued
										? { stored: true } : { refused: "native import was not confirmed" };
								} finally {
									this.bridge.applying--;
									this.memorySaving = false;
								}
							}
						}
					}
				}
			}
		} catch {
			if (attempted) out = { refused: "native import was not confirmed" };
		}
		if (this.bridge.wire === wire) this.bridge.send("bridge.memory_reply", { n, ...out });
	}


}

const adapters = new WeakMap<Bridge, WorkerMemory>();
export function attach(bridge: Bridge, role: unknown, wire: Wire, session: string, helpers: BridgeHelpers): WorkerMemory | undefined {
	if (bridge.wire !== wire || bridge.session !== session || !bridge.key || bridge.parent) return;
	if (!(role === "source" && bridge.role === "lane") && !(role === "sink" && bridge.role === "lead")) return;
	let adapter = adapters.get(bridge);
	if (!adapter) adapters.set(bridge, adapter = new WorkerMemory(bridge, helpers));
	adapter.bind(role, wire);
	return adapter;
}
