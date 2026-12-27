/**
 * The only way out of an isolated agent: tunnels to the hosts named as arguments.
 * The project of a benchmark, with its solution, may well be public somewhere.
 */
import { createServer } from "node:http";
import { connect } from "node:net";

export function gateway(hosts: readonly string[], port = 443) {
  const server = createServer((_request, response) => {
    // Unencrypted requests could name any host.
    response.writeHead(403).end();
  });
  server.on("connect", (request, client, head) => {
    const target = request.url ?? "";
    client.on("error", () => client.destroy());
    if (!hosts.some((host) => target === `${host}:${port}`)) {
      console.error(`refused ${target}`);
      client.end("HTTP/1.1 403 Forbidden\r\n\r\n");
      return;
    }
    const [host] = target.split(":");
    const upstream = connect(port, host, () => {
      client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
      upstream.write(head);
      upstream.pipe(client);
      client.pipe(upstream);
    });
    upstream.on("error", () => client.destroy());
    client.on("close", () => upstream.destroy());
  });
  return server;
}

if (import.meta.main) {
  gateway(process.argv.slice(2)).listen(8080, () => console.error("ready"));
}
