import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  createServer,
  type IncomingMessage,
  type ServerResponse,
} from "node:http";
import type { AddressInfo } from "node:net";
import { test } from "node:test";

import {
  assetUrl,
  clientTarget,
  download,
  pinnedDigest,
  verify,
} from "./client.ts";

const retry = { attempts: 2, delayMs: 0 };

/** Serves `handler` on a free port and returns its base URL. */
async function serve(
  handler: (request: IncomingMessage, response: ServerResponse) => void,
): Promise<{ url: string; close: () => void }> {
  const server = createServer(handler);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${String(port)}/client`,
    close: () => server.close(),
  };
}

/** Sends half of the promised body and then drops the connection. */
function dropBody(response: ServerResponse): void {
  response.writeHead(200, { "content-length": "8" });
  response.write("clie");
  response.socket?.destroy();
}

test("clients exist for Linux on x64 and arm64", () => {
  assert.equal(clientTarget("linux", "x64"), "x86_64-unknown-linux-musl");
  assert.equal(clientTarget("linux", "arm64"), "aarch64-unknown-linux-musl");
  assert.equal(clientTarget("darwin", "arm64"), undefined);
  assert.equal(clientTarget("linux", "riscv64"), undefined);
});

test("asset URLs point at the client release", () => {
  assert.equal(
    assetUrl("x86_64-unknown-linux-musl", "1.2.3"),
    "https://codeberg.org/inomotech/calf-granary/releases/download/client-v1.2.3/calf-granary-client-x86_64-unknown-linux-musl",
  );
});

test("an empty or missing digest is refused", () => {
  const hash = "a".repeat(64);
  assert.equal(pinnedDigest("x", { x: hash }), hash);
  assert.throws(() => pinnedDigest("x", { x: "" }), /pins no client digest/);
  assert.throws(() => pinnedDigest("x", {}), /pins no client digest for x/);
});

test("verify rejects data with another hash", () => {
  const data = new TextEncoder().encode("client");
  const hash = createHash("sha256").update(data).digest("hex");
  verify(data, hash);
  assert.throws(() => verify(data, "0".repeat(64)), /expected 0{64}/);
});

test("a dropped download is tried again", async () => {
  let requests = 0;
  const server = await serve((_request, response) => {
    requests++;
    if (requests === 1) {
      dropBody(response);
    } else {
      response.end("client!!");
    }
  });
  try {
    const data = await download(server.url, retry);
    assert.equal(new TextDecoder().decode(data), "client!!");
    assert.equal(requests, 2);
  } finally {
    server.close();
  }
});

test("a failed download names the URL and the network error", async () => {
  const server = await serve((_request, response) => dropBody(response));
  try {
    await assert.rejects(download(server.url, retry), (err: Error) => {
      assert.match(
        err.message,
        /^downloading http:\/\/127\.0\.0\.1:\d+\/client /,
      );
      assert.match(
        err.message,
        /failed after 2 tries: .+ \(other side closed\)$/,
      );
      return true;
    });
  } finally {
    server.close();
  }
});

test("a missing client isn't tried again", async () => {
  let requests = 0;
  const server = await serve((_request, response) => {
    requests++;
    response.statusCode = 404;
    response.end();
  });
  try {
    await assert.rejects(
      download(server.url, retry),
      /client failed: HTTP 404$/,
    );
    assert.equal(requests, 1);
  } finally {
    server.close();
  }
});
