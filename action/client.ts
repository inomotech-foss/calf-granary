// Downloading the calf-granary-client release that matches the action.

import { createHash } from "node:crypto";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import pinned from "./client.json" with { type: "json" };
import { describe, info } from "./runner.ts";

const releases =
  "https://codeberg.org/inomotech/calf-granary/releases/download";

/** The client target for a Node platform and architecture, if there is one. */
export function clientTarget(
  platform: string,
  arch: string,
): string | undefined {
  const targets: Record<string, string> = {
    x64: "x86_64-unknown-linux-musl",
    arm64: "aarch64-unknown-linux-musl",
  };
  return platform === "linux" ? targets[arch] : undefined;
}

/** The download URL of the pinned client for `target`. */
export function assetUrl(target: string, version = pinned.version): string {
  return `${releases}/client-v${version}/calf-granary-client-${target}`;
}

/** The SHA-256 hash that the action pins for `target`. */
export function pinnedDigest(
  target: string,
  digests: Readonly<Record<string, string>> = pinned.digests,
): string {
  const digest = digests[target] ?? "";
  if (digest === "") {
    throw new Error(`the action pins no client digest for ${target}`);
  }
  return digest;
}

/** Fails unless `data` has the SHA-256 hash `expected`. */
export function verify(data: Uint8Array, expected: string): void {
  const actual = createHash("sha256").update(data).digest("hex");
  if (actual !== expected) {
    throw new Error(
      `the client download has the hash ${actual}, expected ${expected}`,
    );
  }
}

/** Downloads and verifies the client into `cacheDir` and returns its path. */
export async function installClient(
  target: string,
  cacheDir: string,
): Promise<string> {
  const digest = pinnedDigest(target);
  const dir = join(cacheDir, "calf-granary-client", digest);
  const program = join(dir, "calf-granary-client");
  if (existsSync(program)) {
    verify(readFileSync(program), digest);
    return program;
  }
  const data = await download(assetUrl(target));
  verify(data, digest);
  mkdirSync(dir, { recursive: true });
  const partial = `${program}.${process.pid}`;
  writeFileSync(partial, data);
  chmodSync(partial, 0o755);
  renameSync(partial, program);
  return program;
}

/** How often to try a download, and the delay that grows after each try. */
export interface Retry {
  readonly attempts: number;
  readonly delayMs: number;
}

/** An HTTP response that isn't a success. */
class StatusError extends Error {
  readonly status: number;

  constructor(status: number) {
    super(`HTTP ${String(status)}`);
    this.status = status;
  }
}

/** Fetches a URL into memory, retrying network and server errors. */
export async function download(
  url: string,
  { attempts, delayMs }: Retry = { attempts: 3, delayMs: 2000 },
): Promise<Uint8Array> {
  for (let attempt = 1; ; attempt++) {
    try {
      const response = await fetch(url);
      if (!response.ok) {
        throw new StatusError(response.status);
      }
      return new Uint8Array(await response.arrayBuffer());
    } catch (err) {
      const permanent = err instanceof StatusError && err.status < 500;
      if (permanent || attempt >= attempts) {
        const tries = attempt === 1 ? "" : ` after ${String(attempt)} tries`;
        throw new Error(`downloading ${url} failed${tries}: ${describe(err)}`);
      }
      info(`downloading ${url} failed: ${describe(err)}, trying again`);
      await sleep(delayMs * attempt);
    }
  }
}
