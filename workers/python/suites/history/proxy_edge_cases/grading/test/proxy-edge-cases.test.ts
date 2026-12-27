import { connect } from "node:net";

import { afterEach, expect, it } from "vitest";

import { LocalProxy } from "../src/proxy/local-proxy.js";
import {
  anthropicHeaders,
  proxyRequest,
  startMockUpstream,
  startTestProxy,
  VALID_MESSAGES_BODY,
  wait,
  type MockUpstream,
} from "./helpers/proxy.js";

const upstreams: MockUpstream[] = [];
const proxies: LocalProxy[] = [];

afterEach(async () => {
  for (const proxy of proxies.splice(0)) {
    await proxy.stop();
  }
  for (const upstream of upstreams.splice(0)) {
    await upstream.close();
  }
});

async function mockUpstream(): Promise<MockUpstream> {
  const upstream = await startMockUpstream();
  upstreams.push(upstream);
  return upstream;
}

it("leaves no listener when a running proxy is stopped, started and stopped at once", async () => {
  const { proxy, url } = await startTestProxy((await mockUpstream()).url);
  proxies.push(proxy);
  // Whether the start in between succeeds is not said. Nothing may listen afterwards.
  const [, between] = await Promise.allSettled([proxy.stop(), proxy.start(), proxy.stop()]);
  expect(proxy.address).toBeUndefined();
  const urls = between.status === "fulfilled" ? [url, between.value.url] : [url];
  for (const old of urls) {
    await expect(proxyRequest(old, { path: "/__skimroom/status" })).rejects.toThrow();
  }
});

it("binds to [::1] just as it does to ::1", async () => {
  const upstream = await mockUpstream();
  const outcome = async (host: string): Promise<unknown> => {
    const proxy = new LocalProxy({ host, port: 0, upstreamBaseUrl: upstream.url });
    proxies.push(proxy);
    try {
      const address = await proxy.start();
      const path = "/__skimroom/status";
      const { statusCode } = await proxyRequest(address.url, { method: "GET", path });
      return { host: address.host, statusCode };
    } catch (error) {
      // A computer without IPv6 can bind to neither of them, for the same reason.
      return { code: (error as { code?: unknown }).code, message: String(error) };
    }
  };
  expect(await outcome("[::1]")).toEqual(await outcome("::1"));
});

it("checks ports in Host headers, also after an IPv6 address", async () => {
  const upstream = await mockUpstream();
  const { proxy, url } = await startTestProxy(upstream.url);
  proxies.push(proxy);
  const statusFor = async (host: string): Promise<number> => {
    const body = JSON.stringify(VALID_MESSAGES_BODY);
    return (await proxyRequest(url, { headers: anthropicHeaders({ host }), body })).statusCode;
  };
  for (const host of ["[::1]:", "[::1]:65536", "localhost:65536", "[127.0.0.1]:8787"]) {
    expect(await statusFor(host), host).toBe(400);
  }
  expect(upstream.requests).toHaveLength(0);
  for (const host of ["[::1]", "[::1]:65535", "localhost:65535"]) {
    expect(await statusFor(host), host).toBe(200);
  }
});

it("counts the bytes of a request whose upload is aborted", async () => {
  const upstream = await mockUpstream();
  const { proxy, address } = await startTestProxy(upstream.url);
  proxies.push(proxy);
  const socket = connect({ host: "127.0.0.1", port: address.port });
  socket.on("error", () => undefined);
  socket.write(
    "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n" +
      "Content-Length: 100000\r\n\r\n",
  );
  for (const size of [3_000, 1_234]) {
    socket.write("x".repeat(size));
    await wait(300);
  }
  socket.destroy();
  for (let waited = 0; proxy.records.length === 0 && waited < 5_000; waited += 50) {
    await wait(50);
  }
  expect(proxy.records).toHaveLength(1);
  expect(proxy.records[0]?.requestBytes).toBe(4_234);
  expect(upstream.requests).toHaveLength(0);
}, 15_000);
