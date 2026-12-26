#!/usr/bin/env bun
import { chmod, mkdir, rm } from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const COMPOSE_FILE = path.join(REPO_ROOT, "docker", "docker-compose.yml");
const COMPOSE_PROJECT = "lore-sim";
const COMPOSE_PROFILE = "single-vps";
const SERVICE_NAME = "single-vps";

const SIM_DIR = "/tmp/lore-vps-sim";
const KEYS_DIR = path.join(SIM_DIR, "keys");
const KNOWN_HOSTS = path.join(SIM_DIR, "known_hosts");
const SSH_CONFIG = path.join(SIM_DIR, "ssh_config");
const EMPTY_CONFIG = path.join(SIM_DIR, "empty-config.toml");
const WORK_DIR = path.join(SIM_DIR, "work");
const DEMO_WORK_DIR = path.join(WORK_DIR, "demo");
const OUTSIDE_WORK_DIR = path.join(WORK_DIR, "outside");

const PROTOCOL_VERSION = 1;
const REMOTE_DB = "/var/lib/lore/lore.db";
const REMOTE_REPOS_DIR = "/srv/git";
const REMOTE_DEMO_BARE = "/srv/git/demo.git";

interface ResponseEnvelope {
  req_id: number;
  type: string;
  server_version?: number;
  user?: string;
  code?: string;
  message?: string;
  detail?: {
    item: {
      id: number;
      status: string;
      title: string;
      author: string;
    };
  };
  comment?: {
    comment: {
      id: number;
      author: string;
      body: string;
    };
  };
}

class SshNdjsonClient {
  private readonly proc: ReturnType<typeof Bun.spawn<"pipe", "pipe", "pipe">>;
  private readonly reader: ReadableStreamDefaultReader<Uint8Array>;
  private readonly decoder = new TextDecoder();
  private buffer = "";
  private stderrOutput = "";
  private readonly stderrDone: Promise<void>;
  private nextReqId = 1;
  private closed = false;

  constructor(sshConfigPath: string, hostAlias: string, remoteCmd = "lored") {
    this.proc = Bun.spawn(
      ["ssh", "-T", "-o", "BatchMode=yes", "-F", sshConfigPath, hostAlias, remoteCmd],
      {
        stdin: "pipe",
        stdout: "pipe",
        stderr: "pipe",
      },
    );
    this.reader = this.proc.stdout.getReader();
    this.stderrDone = this.drainStderr();
  }

  private async drainStderr(): Promise<void> {
    const errReader = this.proc.stderr.getReader();
    const errDecoder = new TextDecoder();
    try {
      while (true) {
        const { done, value } = await errReader.read();
        if (done) break;
        this.stderrOutput += errDecoder.decode(value, { stream: true });
      }
      this.stderrOutput += errDecoder.decode();
    } finally {
      errReader.releaseLock();
    }
  }

  private async readLine(): Promise<string> {
    while (true) {
      const nlIndex = this.buffer.indexOf("\n");
      if (nlIndex !== -1) {
        const line = this.buffer.slice(0, nlIndex).replace(/\r$/, "");
        this.buffer = this.buffer.slice(nlIndex + 1);
        return line;
      }
      const { done, value } = await this.reader.read();
      if (done) {
        await this.stderrDone;
        throw new Error(
          `SSH NDJSON session closed stdout unexpectedly. stderr: ${this.stderrOutput.trim()}`,
        );
      }
      this.buffer += this.decoder.decode(value, { stream: true });
    }
  }

  async rawRequest(payload: Record<string, unknown>): Promise<ResponseEnvelope> {
    if (this.closed) {
      throw new Error("SshNdjsonClient is already closed");
    }
    const reqId = this.nextReqId++;
    const wireLine = `${JSON.stringify({ req_id: reqId, ...payload })}\n`;
    this.proc.stdin.write(wireLine);
    await this.proc.stdin.flush();

    const raw = await this.readLine();
    let resp: ResponseEnvelope;
    try {
      resp = JSON.parse(raw) as ResponseEnvelope;
    } catch (err) {
      throw new Error(`Invalid NDJSON line from server (${JSON.stringify(raw)}): ${err}`);
    }
    if (resp.req_id !== reqId) {
      throw new Error(`req_id mismatch: expected ${reqId}, got ${resp.req_id}`);
    }
    return resp;
  }

  async requestOk(payload: Record<string, unknown>): Promise<ResponseEnvelope> {
    const resp = await this.rawRequest(payload);
    if (resp.type === "error") {
      throw new Error(`lored error [${resp.code ?? "unknown"}]: ${resp.message ?? ""}`);
    }
    return resp;
  }

  async connect(): Promise<string> {
    const resp = await this.requestOk({
      type: "hello",
      protocol_version: PROTOCOL_VERSION,
    });
    if (resp.type !== "hello_ok" || !resp.user) {
      throw new Error(`expected hello_ok with user, got ${JSON.stringify(resp)}`);
    }
    return resp.user;
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    await this.proc.stdin.end();
    this.reader.releaseLock();
    const code = await this.proc.exited;
    await this.stderrDone;
    if (code !== 0) {
      throw new Error(
        `SSH NDJSON session exited with code ${code}. stderr: ${this.stderrOutput.trim()}`,
      );
    }
  }
}

interface SimOptions {
  port: string;
  release: boolean;
  skipBuild: boolean;
  keep: boolean;
  reset: boolean;
}

interface CmdResult {
  exitCode: number;
  stdout: string;
  stderr: string;
}

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) {
    throw new Error(`ASSERTION FAILED: ${message}`);
  }
}

function assertContains(haystack: string, needle: string, label: string): void {
  if (!haystack.includes(needle)) {
    throw new Error(
      `ASSERTION FAILED (${label}): expected output to contain ${JSON.stringify(needle)}\n--- actual ---\n${haystack}\n--------------`,
    );
  }
}

function shellSingleQuote(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

function printUsage(): void {
  console.log(`Usage: bun scripts/vps-sim.ts <--up|--test|--down> [options]

Docker single-VPS simulator (OpenSSH + lored + bare Git + post-receive hook)
with a zero-dependency Bun harness. All ephemeral keys, SSH configs, known_hosts,
and cloned repos live strictly under /tmp/lore-vps-sim.

Modes (choose exactly one):
  --up                Start single-vps, provision keys & demo.git, print exports
  --test              Run the fail-fast E2E suite over real OpenSSH
  --down              Tear down containers, named volumes, and /tmp/lore-vps-sim

Options:
  --reset             Wipe containers, volumes, and /tmp/lore-vps-sim before --up
  --skip-build        Reuse existing Docker image and local lore binary
  --release           Build and run release binaries (lore + container lored)
  --keep              With --test, leave containers and /tmp/lore-vps-sim running
  --port <port>       Loopback SSH port (default: $LORE_SIM_SSH_PORT or 2222)
  -h, --help          Show this help message and exit`);
}

function composeEnv(opts: SimOptions): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) env[key] = value;
  }
  env.LORE_SIM_SSH_PORT = opts.port;
  env.LORE_SIM_CARGO_PROFILE = opts.release ? "release" : "debug";
  return env;
}

function composeBaseArgs(): string[] {
  return [
    "compose",
    "-p",
    COMPOSE_PROJECT,
    "-f",
    COMPOSE_FILE,
    "--profile",
    COMPOSE_PROFILE,
  ];
}

function cleanEnvForLore(extra: Record<string, string> = {}): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) env[key] = value;
  }
  delete env.LORE_LOCAL_CMD;
  delete env.LORE_HOST;
  delete env.LORE_CONFIG;
  delete env.LORE_SSH_CONFIG;
  env.LORE_CONFIG = EMPTY_CONFIG;
  for (const [key, value] of Object.entries(extra)) {
    env[key] = value;
  }
  return env;
}

function gitSshCommand(sshConfigPath = SSH_CONFIG): string {
  return `ssh -F ${shellSingleQuote(sshConfigPath)} -o BatchMode=yes`;
}

async function runCmd(
  cmd: string[],
  options: {
    cwd?: string;
    env?: Record<string, string>;
    stdinText?: string;
    check?: boolean;
  } = {},
): Promise<CmdResult> {
  const proc = Bun.spawn(cmd, {
    cwd: options.cwd,
    env: options.env,
    stdin: options.stdinText !== undefined ? "pipe" : "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });

  if (options.stdinText !== undefined && proc.stdin) {
    proc.stdin.write(options.stdinText);
    await proc.stdin.end();
  }

  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);

  if (options.check !== false && exitCode !== 0) {
    throw new Error(
      `Command failed (exit ${exitCode}): ${cmd.join(" ")}\nstdout:\n${stdout}\nstderr:\n${stderr}`,
    );
  }
  return { exitCode, stdout, stderr };
}

function loreBinPath(release: boolean): string {
  return path.join(REPO_ROOT, "target", release ? "release" : "debug", "lore");
}

async function ensureLocalLoreBinary(opts: SimOptions): Promise<string> {
  const bin = loreBinPath(opts.release);
  if (!opts.skipBuild) {
    console.log(
      `Building local lore binary (${opts.release ? "release" : "debug"})...`,
    );
    const args = ["build", "-p", "lore-client", "--bin", "lore"];
    if (opts.release) args.push("--release");
    await runCmd(["cargo", ...args], { cwd: REPO_ROOT });
  }
  if (!(await Bun.file(bin).exists())) {
    throw new Error(
      `Local lore binary not found at ${bin}. Re-run without --skip-build.`,
    );
  }
  return bin;
}

async function teardown(opts: SimOptions): Promise<void> {
  console.log("Tearing down lore-sim containers, volumes, and /tmp/lore-vps-sim...");
  const result = await runCmd(
    ["docker", ...composeBaseArgs(), "down", "-v", "--remove-orphans"],
    {
      cwd: REPO_ROOT,
      env: composeEnv(opts),
      check: false,
    },
  );
  if (result.exitCode !== 0 && result.stderr.trim()) {
    console.error(`docker compose down warning: ${result.stderr.trim()}`);
  }
  await rm(SIM_DIR, { recursive: true, force: true });
}

async function ensureKeys(): Promise<{ alicePub: string; bobPub: string; gitPub: string }> {
  await mkdir(KEYS_DIR, { recursive: true, mode: 0o700 });
  const pubs: Record<string, string> = {};

  for (const name of ["alice", "bob", "git"] as const) {
    const keyPath = path.join(KEYS_DIR, `${name}_ed25519`);
    const pubPath = `${keyPath}.pub`;
    if (!(await Bun.file(keyPath).exists()) || !(await Bun.file(pubPath).exists())) {
      await rm(keyPath, { force: true });
      await rm(pubPath, { force: true });
      await runCmd([
        "ssh-keygen",
        "-q",
        "-t",
        "ed25519",
        "-N",
        "",
        "-C",
        `${name}@lore-sim`,
        "-f",
        keyPath,
      ]);
    }
    await chmod(keyPath, 0o600);
    pubs[name] = (await Bun.file(pubPath).text()).trim();
  }

  return {
    alicePub: pubs.alice,
    bobPub: pubs.bob,
    gitPub: pubs.git,
  };
}

async function startContainer(opts: SimOptions): Promise<void> {
  const upArgs = ["docker", ...composeBaseArgs(), "up", "-d"];
  upArgs.push(opts.skipBuild ? "--no-build" : "--build");
  console.log(
    `Starting ${SERVICE_NAME} on 127.0.0.1:${opts.port} (${opts.skipBuild ? "no-build" : "build"}, profile=${opts.release ? "release" : "debug"})...`,
  );
  await runCmd(upArgs, {
    cwd: REPO_ROOT,
    env: composeEnv(opts),
  });
}

async function waitForSshdAndCaptureHostKey(port: string): Promise<string> {
  const deadline = Date.now() + 30_000;
  let lastStderr = "";
  while (Date.now() < deadline) {
    const res = await runCmd(
      ["ssh-keyscan", "-p", port, "-t", "ed25519", "127.0.0.1"],
      { check: false },
    );
    const lines = res.stdout
      .split("\n")
      .map((line) => line.trim())
      .filter((line) => line.length > 0 && !line.startsWith("#") && line.includes("ssh-ed25519"));
    if (res.exitCode === 0 && lines.length > 0) {
      return `${lines.join("\n")}\n`;
    }
    lastStderr = res.stderr.trim();
    await Bun.sleep(200);
  }
  throw new Error(
    `Timed out waiting for sshd on 127.0.0.1:${port}. Last ssh-keyscan stderr: ${lastStderr}`,
  );
}

async function writeClientSshFiles(port: string, knownHostsContent: string): Promise<void> {
  await mkdir(SIM_DIR, { recursive: true, mode: 0o700 });
  await mkdir(WORK_DIR, { recursive: true });
  await mkdir(OUTSIDE_WORK_DIR, { recursive: true });

  await Bun.write(KNOWN_HOSTS, knownHostsContent);
  await chmod(KNOWN_HOSTS, 0o600);

  await Bun.write(EMPTY_CONFIG, "");

  const aliceKey = path.join(KEYS_DIR, "alice_ed25519");
  const bobKey = path.join(KEYS_DIR, "bob_ed25519");
  const gitKey = path.join(KEYS_DIR, "git_ed25519");

  const sshConfig = `# Generated by scripts/vps-sim.ts — ephemeral, do not commit.
Host lore-sim-alice
  HostName 127.0.0.1
  Port ${port}
  User lore
  IdentityFile ${aliceKey}
  IdentitiesOnly yes
  UserKnownHostsFile ${KNOWN_HOSTS}
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  ControlMaster no
  BatchMode yes

Host lore-sim-bob
  HostName 127.0.0.1
  Port ${port}
  User lore
  IdentityFile ${bobKey}
  IdentitiesOnly yes
  UserKnownHostsFile ${KNOWN_HOSTS}
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  ControlMaster no
  BatchMode yes

Host git-sim
  HostName 127.0.0.1
  Port ${port}
  User git
  IdentityFile ${gitKey}
  IdentitiesOnly yes
  UserKnownHostsFile ${KNOWN_HOSTS}
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  ControlMaster no
  BatchMode yes
`;
  await Bun.write(SSH_CONFIG, sshConfig);
  await chmod(SSH_CONFIG, 0o600);
}

async function provisionContainerKeysAndRepo(
  opts: SimOptions,
  pubs: { alicePub: string; bobPub: string; gitPub: string },
): Promise<void> {
  const loreAuthorizedKeys = [
    `restrict,command="/usr/local/bin/lored --db ${REMOTE_DB} --user alice --repos-dir ${REMOTE_REPOS_DIR}" ${pubs.alicePub}`,
    `restrict,command="/usr/local/bin/lored --db ${REMOTE_DB} --user bob --repos-dir ${REMOTE_REPOS_DIR}" ${pubs.bobPub}`,
    "",
  ].join("\n");

  const gitAuthorizedKeys = `${pubs.gitPub}\n`;

  await runCmd(
    [
      "docker",
      ...composeBaseArgs(),
      "exec",
      "-T",
      SERVICE_NAME,
      "sh",
      "-eu",
      "-c",
      [
        "mkdir -p /var/lib/lore/.ssh /home/git/.ssh",
        "chown lore:git /var/lib/lore && chmod 2770 /var/lib/lore",
        "chown lore:lore /var/lib/lore/.ssh && chmod 0700 /var/lib/lore/.ssh",
        "cat > /var/lib/lore/.ssh/authorized_keys",
        "chown lore:lore /var/lib/lore/.ssh/authorized_keys && chmod 0600 /var/lib/lore/.ssh/authorized_keys",
      ].join(" && "),
    ],
    { cwd: REPO_ROOT, env: composeEnv(opts), stdinText: loreAuthorizedKeys },
  );

  await runCmd(
    [
      "docker",
      ...composeBaseArgs(),
      "exec",
      "-T",
      SERVICE_NAME,
      "sh",
      "-eu",
      "-c",
      [
        "chown git:git /home/git/.ssh && chmod 0700 /home/git/.ssh",
        "cat > /home/git/.ssh/authorized_keys",
        "chown git:git /home/git/.ssh/authorized_keys && chmod 0600 /home/git/.ssh/authorized_keys",
      ].join(" && "),
    ],
    { cwd: REPO_ROOT, env: composeEnv(opts), stdinText: gitAuthorizedKeys },
  );

  const postReceiveHook = `#!/bin/sh
REPO_NAME="$(basename "$(pwd)" .git)"
exec /usr/local/bin/lored ingest-hook \\
  --db ${REMOTE_DB} \\
  --repo "$REPO_NAME" \\
  --git-dir "$(pwd)"
`;

  await runCmd(
    [
      "docker",
      ...composeBaseArgs(),
      "exec",
      "-T",
      SERVICE_NAME,
      "sh",
      "-eu",
      "-c",
      [
        `if [ ! -d ${REMOTE_DEMO_BARE}/objects ]; then`,
        `  su -s /bin/sh git -c "git init --bare --shared=group --initial-branch=main ${REMOTE_DEMO_BARE}"`,
        `fi`,
        `cat > ${REMOTE_DEMO_BARE}/hooks/post-receive`,
        `chown git:git ${REMOTE_DEMO_BARE}/hooks/post-receive`,
        `chmod 0755 ${REMOTE_DEMO_BARE}/hooks/post-receive`,
        `chmod -R g+rX ${REMOTE_DEMO_BARE}`,
      ].join("\n"),
    ],
    { cwd: REPO_ROOT, env: composeEnv(opts), stdinText: postReceiveHook },
  );
}

async function ensureLocalDemoClone(): Promise<void> {
  const gitEnv = {
    ...process.env,
    GIT_SSH_COMMAND: gitSshCommand(),
    GIT_AUTHOR_NAME: "Alice Sim",
    GIT_AUTHOR_EMAIL: "alice@lore-sim.local",
    GIT_COMMITTER_NAME: "Alice Sim",
    GIT_COMMITTER_EMAIL: "alice@lore-sim.local",
  } as Record<string, string>;

  if (!(await Bun.file(path.join(DEMO_WORK_DIR, ".git", "HEAD")).exists())) {
    await rm(DEMO_WORK_DIR, { recursive: true, force: true });
    await runCmd(["git", "clone", `git-sim:${REMOTE_DEMO_BARE}`, DEMO_WORK_DIR], {
      env: gitEnv,
    });
  }

  const headCheck = await runCmd(["git", "-C", DEMO_WORK_DIR, "rev-parse", "--verify", "HEAD"], {
    env: gitEnv,
    check: false,
  });

  if (headCheck.exitCode !== 0) {
    await runCmd(["git", "-C", DEMO_WORK_DIR, "symbolic-ref", "HEAD", "refs/heads/main"], {
      env: gitEnv,
    });
    await mkdir(path.join(DEMO_WORK_DIR, "src"), { recursive: true });
    const lines = Array.from({ length: 12 }, (_, idx) => {
      const n = idx + 1;
      return `pub fn step_${n}() -> u32 { ${n} }`;
    }).join("\n");
    await Bun.write(path.join(DEMO_WORK_DIR, "src", "lib.rs"), `${lines}\n`);
    await Bun.write(
      path.join(DEMO_WORK_DIR, "README.md"),
      "# demo\n\nSynthetic repository hosted inside lore-sim single-vps.\n",
    );
    await runCmd(["git", "-C", DEMO_WORK_DIR, "add", "."], { env: gitEnv });
    await runCmd(
      ["git", "-C", DEMO_WORK_DIR, "commit", "-m", "chore: initial demo repository"],
      { env: gitEnv },
    );
    await runCmd(["git", "-C", DEMO_WORK_DIR, "push", "-u", "origin", "main"], {
      env: gitEnv,
    });
  }
}

async function provisionAll(opts: SimOptions): Promise<string> {
  const loreBin = await ensureLocalLoreBinary(opts);
  const pubs = await ensureKeys();
  await startContainer(opts);
  const hostKey = await waitForSshdAndCaptureHostKey(opts.port);
  await writeClientSshFiles(opts.port, hostKey);
  await provisionContainerKeysAndRepo(opts, pubs);
  await ensureLocalDemoClone();
  return loreBin;
}

async function runUp(opts: SimOptions): Promise<void> {
  if (opts.reset) {
    await teardown(opts);
  }
  const loreBin = await provisionAll(opts);

  for (const host of ["lore-sim-alice", "lore-sim-bob"] as const) {
    const res = await runCmd([loreBin, "ls", "--all-repos"], {
      cwd: DEMO_WORK_DIR,
      env: cleanEnvForLore({
        LORE_SSH_CONFIG: SSH_CONFIG,
        LORE_HOST: host,
      }),
    });
    assert(res.exitCode === 0, `connectivity check failed for ${host}`);
  }

  console.log(`\nSingle-VPS simulator is ready (127.0.0.1:${opts.port}).`);
  console.log("State directory: /tmp/lore-vps-sim (your real $HOME and ~/.ssh are untouched).\n");
  console.log("Copy-pasteable shell exports:");
  console.log("  unset LORE_LOCAL_CMD");
  console.log(`  export LORE_SSH_CONFIG=${shellSingleQuote(SSH_CONFIG)}`);
  console.log(`  export LORE_CONFIG=${shellSingleQuote(EMPTY_CONFIG)}`);
  console.log("  export LORE_HOST=lore-sim-alice");
  console.log(`  export GIT_SSH_COMMAND=${shellSingleQuote(gitSshCommand())}`);
  console.log("\nQuickstart:");
  console.log(`  cd ${DEMO_WORK_DIR}`);
  console.log(`  ${shellSingleQuote(loreBin)} -v`);
  console.log(`  ${shellSingleQuote(loreBin)} new --ref src/lib.rs:2-4 -t bug "Try real SSH"`);
  console.log(`  LORE_HOST=lore-sim-bob ${shellSingleQuote(loreBin)} ls --all-repos`);
  console.log("\nTeardown:");
  console.log("  bun scripts/vps-sim.ts --down");
}

async function runTests(opts: SimOptions): Promise<void> {
  await teardown(opts);
  const started = Date.now();
  let passed = 0;

  const step = async (name: string, fn: () => Promise<void>): Promise<void> => {
    const t0 = Date.now();
    console.log(`\n[${passed + 1}/7] ${name}`);
    await fn();
    passed++;
    console.log(`  PASS (${Date.now() - t0}ms)`);
  };

  try {
    const loreBin = await provisionAll(opts);
    const gitEnv = {
      ...process.env,
      GIT_SSH_COMMAND: gitSshCommand(),
      GIT_AUTHOR_NAME: "Alice Sim",
      GIT_AUTHOR_EMAIL: "alice@lore-sim.local",
      GIT_COMMITTER_NAME: "Alice Sim",
      GIT_COMMITTER_EMAIL: "alice@lore-sim.local",
    } as Record<string, string>;

    // 1. Real SSH handshake + forced-command identity (alice vs bob), ignoring client remote_cmd.
    await step("SSH handshake, LORE_SSH_CONFIG verbose log, and forced-command identity", async () => {
      const forcedCfgPath = path.join(SIM_DIR, "forced-cmd-test.toml");
      await Bun.write(
        forcedCfgPath,
        'host = "lore-sim-alice"\nremote_cmd = "definitely-nonexistent-remote-cmd"\n',
      );
      const aliceRes = await runCmd([loreBin, "-v", "ls", "--all-repos"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({
          LORE_CONFIG: forcedCfgPath,
          LORE_SSH_CONFIG: SSH_CONFIG,
        }),
      });
      assertContains(aliceRes.stderr, "LORE_SSH_CONFIG", "verbose LORE_SSH_CONFIG source");
      assertContains(aliceRes.stderr, `-F ${SSH_CONFIG}`, "verbose ssh -F argv");
      assertContains(
        aliceRes.stderr,
        "definitely-nonexistent-remote-cmd",
        "client remote_cmd passed on argv",
      );
      assertContains(aliceRes.stderr, '"user":"alice"', "forced command alice identity");

      const bobRes = await runCmd([loreBin, "-v", "ls", "--all-repos"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-bob",
        }),
      });
      assertContains(bobRes.stderr, '"user":"bob"', "forced command bob identity");
    });

    // 2. CLI CRUD round-trip over SSH.
    await step("CLI CRUD round-trip over SSH (new, ls, piped show)", async () => {
      const created = await runCmd(
        [loreBin, "new", "-t", "bug", "-t", "backend", "--ref", "src/lib.rs:2-4", "SSH CRUD issue"],
        {
          cwd: DEMO_WORK_DIR,
          env: cleanEnvForLore({
            LORE_SSH_CONFIG: SSH_CONFIG,
            LORE_HOST: "lore-sim-alice",
          }),
        },
      );
      assertContains(created.stdout, "Created issue #1 in demo", "lore new stdout");

      const lsLocal = await runCmd([loreBin, "ls"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-alice",
        }),
      });
      assertContains(lsLocal.stdout, "#1", "lore ls id");
      assertContains(lsLocal.stdout, "bug", "lore ls tag bug");
      assertContains(lsLocal.stdout, "backend", "lore ls tag backend");
      assertContains(lsLocal.stdout, "alice", "lore ls author");

      const lsAll = await runCmd([loreBin, "ls", "--all-repos"], {
        cwd: OUTSIDE_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-alice",
        }),
      });
      assertContains(lsAll.stdout, "REPO", "lore ls --all-repos header");
      assertContains(lsAll.stdout, "demo", "lore ls --all-repos repo name");
      assertContains(lsAll.stdout, "#1", "lore ls --all-repos item");

      const show1 = await runCmd([loreBin, "1"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-alice",
        }),
      });
      assertContains(show1.stdout, "# #1 SSH CRUD issue", "lore 1 title");
      assertContains(show1.stdout, "src/lib.rs:2-4", "lore 1 ref header");
      assertContains(show1.stdout, "pub fn step_2() -> u32 { 2 }", "lore 1 line 2");
      assertContains(show1.stdout, "pub fn step_4() -> u32 { 4 }", "lore 1 line 4");
    });

    // 3. Multi-user author-only permissions (bob vs alice).
    await step("Multi-user permissions: bob comment/close/reopen allowed, edit/delete forbidden", async () => {
      const bob = new SshNdjsonClient(SSH_CONFIG, "lore-sim-bob", "ignored-by-forced-cmd");
      try {
        const user = await bob.connect();
        assert(user === "bob", `expected user bob, got ${user}`);

        const commentResp = await bob.requestOk({
          type: "add_comment",
          item_id: 1,
          body: "Bob checked this over real OpenSSH.",
          code_refs: [],
        });
        assert(
          commentResp.comment?.comment.author === "bob",
          `expected comment author bob, got ${JSON.stringify(commentResp)}`,
        );

        const closedResp = await bob.requestOk({
          type: "set_item_status",
          id: 1,
          status: "closed",
        });
        assert(
          closedResp.detail?.item.status === "closed",
          "bob should be able to close alice's item",
        );

        const reopenedResp = await bob.requestOk({
          type: "set_item_status",
          id: 1,
          status: "open",
        });
        assert(
          reopenedResp.detail?.item.status === "open",
          "bob should be able to reopen alice's item",
        );

        const editResp = await bob.rawRequest({
          type: "update_item",
          id: 1,
          title: "Hijacked title",
        });
        assert(
          editResp.type === "error" && editResp.code === "forbidden",
          `expected forbidden on bob update_item, got ${JSON.stringify(editResp)}`,
        );

        const delResp = await bob.rawRequest({
          type: "delete_item",
          id: 1,
        });
        assert(
          delResp.type === "error" && delResp.code === "forbidden",
          `expected forbidden on bob delete_item, got ${JSON.stringify(delResp)}`,
        );
      } finally {
        await bob.close();
      }

      const show1 = await runCmd([loreBin, "1"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-alice",
        }),
      });
      assertContains(show1.stdout, "Bob checked this over real OpenSSH.", "bob comment rendered");
      assertContains(show1.stdout, "status: open", "reopened status rendered");
    });

    // 4. Server-side --repos-dir @ref fallback from outside any Git clone.
    await step("Server-side --repos-dir @ref fallback outside Git clone", async () => {
      const created = await runCmd(
        [
          loreBin,
          "new",
          "-d",
          "--repo",
          "demo",
          "--ref",
          "src/lib.rs:5-7",
          "Fallback ref from outside clone",
        ],
        {
          cwd: OUTSIDE_WORK_DIR,
          env: cleanEnvForLore({
            LORE_SSH_CONFIG: SSH_CONFIG,
            LORE_HOST: "lore-sim-bob",
          }),
        },
      );
      assertContains(created.stdout, "Created discussion #2 in demo", "fallback item created");

      const show2 = await runCmd([loreBin, "2"], {
        cwd: OUTSIDE_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: SSH_CONFIG,
          LORE_HOST: "lore-sim-alice",
        }),
      });
      assertContains(show2.stdout, "src/lib.rs:5-7", "fallback ref header");
      assertContains(show2.stdout, "pub fn step_5() -> u32 { 5 }", "fallback line 5");
      assertContains(show2.stdout, "pub fn step_7() -> u32 { 7 }", "fallback line 7");
    });

    // 5. Real git commit + push over SSH triggering bare-repo post-receive -> lored ingest-hook.
    await step("Real git push over SSH triggers post-receive hook (Refs, Fixes, #9999)", async () => {
      // Refs #2 keeps #2 open
      await Bun.write(path.join(DEMO_WORK_DIR, "README.md"), "# demo\n\nRefs update.\n");
      await runCmd(["git", "-C", DEMO_WORK_DIR, "add", "README.md"], { env: gitEnv });
      await runCmd(["git", "-C", DEMO_WORK_DIR, "commit", "-m", "docs: update readme (Refs #2)"], {
        env: gitEnv,
      });
      const refsSha = (
        await runCmd(["git", "-C", DEMO_WORK_DIR, "rev-parse", "--short=7", "HEAD"], { env: gitEnv })
      ).stdout.trim();
      await runCmd(["git", "-C", DEMO_WORK_DIR, "push", "origin", "main"], { env: gitEnv });

      const show2 = await runCmd([loreBin, "2"], {
        cwd: OUTSIDE_WORK_DIR,
        env: cleanEnvForLore({ LORE_SSH_CONFIG: SSH_CONFIG, LORE_HOST: "lore-sim-alice" }),
      });
      assertContains(show2.stdout, "status: open", "Refs #2 keeps #2 open");
      assertContains(show2.stdout, `commit \`${refsSha}\``, "Refs #2 linked SHA");
      assertContains(show2.stdout, "Refs #2", "Refs #2 summary");

      // Fixes #1 closes #1
      await Bun.write(path.join(DEMO_WORK_DIR, "README.md"), "# demo\n\nFixes #1.\n");
      await runCmd(["git", "-C", DEMO_WORK_DIR, "add", "README.md"], { env: gitEnv });
      await runCmd(["git", "-C", DEMO_WORK_DIR, "commit", "-m", "fix: resolve issue (Fixes #1)"], {
        env: gitEnv,
      });
      const fixSha = (
        await runCmd(["git", "-C", DEMO_WORK_DIR, "rev-parse", "--short=7", "HEAD"], { env: gitEnv })
      ).stdout.trim();
      await runCmd(["git", "-C", DEMO_WORK_DIR, "push", "origin", "main"], { env: gitEnv });

      const lsOpen = await runCmd([loreBin, "ls"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({ LORE_SSH_CONFIG: SSH_CONFIG, LORE_HOST: "lore-sim-alice" }),
      });
      assert(!lsOpen.stdout.includes("#1"), "closed #1 should not appear in open lore ls");

      const lsClosed = await runCmd([loreBin, "ls", "--closed"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({ LORE_SSH_CONFIG: SSH_CONFIG, LORE_HOST: "lore-sim-alice" }),
      });
      assertContains(lsClosed.stdout, "#1", "closed #1 appears in --closed");

      const show1 = await runCmd([loreBin, "1"], {
        cwd: DEMO_WORK_DIR,
        env: cleanEnvForLore({ LORE_SSH_CONFIG: SSH_CONFIG, LORE_HOST: "lore-sim-alice" }),
      });
      assertContains(show1.stdout, "status: closed", "Fixes #1 closed status");
      assertContains(show1.stdout, `commit \`${fixSha}\``, "Fixes #1 linked SHA");

      // Fixes #9999 never blocks push
      await Bun.write(path.join(DEMO_WORK_DIR, "README.md"), "# demo\n\nMissing ref.\n");
      await runCmd(["git", "-C", DEMO_WORK_DIR, "add", "README.md"], { env: gitEnv });
      await runCmd(["git", "-C", DEMO_WORK_DIR, "commit", "-m", "chore: Fixes #9999"], {
        env: gitEnv,
      });
      await runCmd(["git", "-C", DEMO_WORK_DIR, "push", "origin", "main"], { env: gitEnv });
    });

    // 6. lore digest over SSH + WAL-safe online SQLite backup & integrity_check.
    await step("lore digest over SSH + WAL-safe online SQLite backup", async () => {
      const digest = await runCmd(
        [loreBin, "digest", "--since", "24h", "--format", "slack-mrkdwn"],
        {
          cwd: OUTSIDE_WORK_DIR,
          env: cleanEnvForLore({
            LORE_SSH_CONFIG: SSH_CONFIG,
            LORE_HOST: "lore-sim-alice",
          }),
        },
      );
      assertContains(digest.stdout, "*demo*", "digest repo heading");
      assertContains(digest.stdout, "`#1`", "digest item #1");
      assertContains(digest.stdout, "`#2`", "digest item #2");
      assertContains(digest.stdout, "opened & closed", "digest status summary");

      const backupRes = await runCmd(
        [
          "docker",
          ...composeBaseArgs(),
          "exec",
          "-T",
          SERVICE_NAME,
          "sh",
          "-eu",
          "-c",
          [
            `MODE="$(sqlite3 ${REMOTE_DB} "PRAGMA journal_mode;")"`,
            `test "$MODE" = "wal" || { echo "expected wal, got $MODE" >&2; exit 1; }`,
            `rm -f /tmp/lore-backup.db`,
            `sqlite3 ${REMOTE_DB} ".backup '/tmp/lore-backup.db'"`,
            `CHECK="$(sqlite3 /tmp/lore-backup.db "PRAGMA integrity_check;")"`,
            `test "$CHECK" = "ok" || { echo "integrity_check failed: $CHECK" >&2; exit 1; }`,
            `COUNT="$(sqlite3 /tmp/lore-backup.db "SELECT COUNT(*) FROM items;")"`,
            `test "$COUNT" = "2" || { echo "expected 2 items, got $COUNT" >&2; exit 1; }`,
            `rm -f /tmp/lore-backup.db`,
            `echo "mode=$MODE check=$CHECK items=$COUNT"`,
          ].join("\n"),
        ],
        { cwd: REPO_ROOT, env: composeEnv(opts) },
      );
      assertContains(backupRes.stdout, "mode=wal check=ok items=2", "WAL backup verification");
    });

    // 7. BatchMode=yes fail-fast checks (missing LORE_SSH_CONFIG & bad host key).
    await step("BatchMode=yes fail-fast (missing LORE_SSH_CONFIG & bad host key)", async () => {
      const missingPath = path.join(SIM_DIR, "missing-ssh-config");
      const missingRes = await runCmd([loreBin, "ls", "--all-repos"], {
        cwd: OUTSIDE_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: missingPath,
          LORE_HOST: "lore-sim-alice",
        }),
        check: false,
      });
      assert(missingRes.exitCode !== 0, "expected non-zero exit for missing LORE_SSH_CONFIG");
      assertContains(missingRes.stderr, "LORE_SSH_CONFIG", "missing config stderr");
      assertContains(missingRes.stderr, "does not exist", "missing config reason");

      const dummyKeyPath = path.join(SIM_DIR, "dummy_host_ed25519");
      await runCmd(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", dummyKeyPath]);
      const dummyPub = (await Bun.file(`${dummyKeyPath}.pub`).text()).trim().split(" ").slice(0, 2).join(" ");
      const badKnownHosts = path.join(SIM_DIR, "bad_known_hosts");
      await Bun.write(badKnownHosts, `[127.0.0.1]:${opts.port} ${dummyPub}\n`);
      const badSshConfig = path.join(SIM_DIR, "bad_ssh_config");
      await Bun.write(
        badSshConfig,
        `Host lore-sim-bad
  HostName 127.0.0.1
  Port ${opts.port}
  User lore
  IdentityFile ${path.join(KEYS_DIR, "alice_ed25519")}
  IdentitiesOnly yes
  UserKnownHostsFile ${badKnownHosts}
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  BatchMode yes
`,
      );

      const t0 = Date.now();
      const badHostRes = await runCmd([loreBin, "ls", "--all-repos"], {
        cwd: OUTSIDE_WORK_DIR,
        env: cleanEnvForLore({
          LORE_SSH_CONFIG: badSshConfig,
          LORE_HOST: "lore-sim-bad",
        }),
        check: false,
      });
      const elapsed = Date.now() - t0;
      assert(badHostRes.exitCode !== 0, "expected non-zero exit for bad host key");
      assert(elapsed < 10_000, `bad host key check hung too long (${elapsed}ms)`);
      assertContains(badHostRes.stderr, "Host key verification failed", "bad host key stderr");
    });

    console.log(`\nAll ${passed} VPS simulator E2E checks passed in ${Date.now() - started}ms.`);
  } finally {
    if (opts.keep) {
      console.log(
        `\n--keep set: leaving containers and ${SIM_DIR} running for debugging.\nRun 'bun scripts/vps-sim.ts --down' when finished.`,
      );
    } else {
      await teardown(opts);
    }
  }
}

async function main(): Promise<void> {
  const { values } = parseArgs({
    args: Bun.argv.slice(2),
    options: {
      up: { type: "boolean", default: false },
      test: { type: "boolean", default: false },
      down: { type: "boolean", default: false },
      reset: { type: "boolean", default: false },
      "skip-build": { type: "boolean", default: false },
      release: { type: "boolean", default: false },
      keep: { type: "boolean", default: false },
      port: { type: "string" },
      help: { type: "boolean", short: "h", default: false },
    },
    strict: true,
  });

  if (values.help) {
    printUsage();
    return;
  }

  const modeCount = Number(values.up) + Number(values.test) + Number(values.down);
  if (modeCount !== 1) {
    printUsage();
    throw new Error("Specify exactly one mode: --up, --test, or --down.");
  }

  const port = values.port ?? process.env.LORE_SIM_SSH_PORT ?? "2222";
  if (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535) {
    throw new Error(`Invalid port '${port}': expected 1..65535.`);
  }

  const opts: SimOptions = {
    port,
    release: values.release,
    skipBuild: values["skip-build"],
    keep: values.keep,
    reset: values.reset,
  };

  if (values.down) {
    await teardown(opts);
  } else if (values.up) {
    await runUp(opts);
  } else {
    await runTests(opts);
  }
}

main().catch((err) => {
  console.error(`\nvps-sim error: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
