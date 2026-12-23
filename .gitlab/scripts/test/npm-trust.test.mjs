import assert from "node:assert/strict";
import { createServer } from "node:http";
import { after, before, test } from "node:test";
import { packageNames, refused } from "../npm-trust.mjs";

let server;
let registry;
const requests = [];
before(async () => {
  server = createServer((request, response) => {
    requests.push([request.method, request.url, request.headers.authorization]);
    const answers = { trusted: [201, '{"token":"npm_secret"}'], untrusted: [404, '{"message":"no trust"}'], broken: [502, "<html>"], empty: [200, "{}"] };
    const [status, body] = answers[request.url.split("%2f")[1]];
    response.writeHead(status).end(body);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  registry = `http://127.0.0.1:${server.address().port}`;
});
after(() => server.close());

test("the packages are the fork's seven", () => {
  assert.deepEqual(packageNames(new URL("../../../packages", import.meta.url).pathname), [
    "@sakiori/fff-bin-darwin-arm64",
    "@sakiori/fff-bin-darwin-x64",
    "@sakiori/fff-bin-linux-arm64-gnu",
    "@sakiori/fff-bin-linux-arm64-musl",
    "@sakiori/fff-bin-linux-x64-gnu",
    "@sakiori/fff-bin-linux-x64-musl",
    "@sakiori/fff-node",
  ]);
});

test("a package that npm gives a token for passes, and every other is named with npm's answer", async () => {
  const problems = await refused(["@s/trusted", "@s/untrusted", "@s/broken", "@s/empty"], "id-token", registry);
  assert.deepEqual(problems, [
    "@s/untrusted: npm answered 404: no trust",
    "@s/broken: npm answered 502: no token and no message",
    "@s/empty: npm answered 200: no token and no message",
  ]);
  assert.deepEqual(requests[0], ["POST", "/-/npm/v1/oidc/token/exchange/package/@s%2ftrusted", "Bearer id-token"]);
});
