import assert from "node:assert/strict";
import { createServer } from "node:http";

import { ApiError, createClient } from "./api.ts";
import { createClient as createHostileClient } from "./hostile.ts";
import { createClient as createKeyedClient } from "./keys.ts";
import { ApiError as ShapedError, createClient as createShapedClient } from "./errors.ts";

const printed = [];
for (const level of ["log", "info", "warn", "error", "debug", "trace"]) {
  console[level] = (...args) => printed.push(args);
}

const user = { id: 7, name: "Ada", role: "admin", tags: [], pair: ["a", 1], scores: {}, kind: "user" };
const requests = [];
let streamClosed;
let reply;

const server = createServer((incoming, outgoing) => {
  const chunks = [];
  incoming.on("data", (chunk) => chunks.push(chunk));
  incoming.on("end", async () => {
    const request = {
      method: incoming.method,
      url: incoming.url,
      headers: incoming.headers,
      body: Buffer.concat(chunks),
    };
    requests.push(request);
    await reply(outgoing, request);
  });
});

const json = (value, status = 200, type = "application/json") => (outgoing) => {
  outgoing.writeHead(status, { "content-type": type });
  outgoing.end(JSON.stringify(value));
};
const empty = (outgoing) => {
  outgoing.writeHead(204);
  outgoing.end();
};
const last = () => requests.at(-1);
const bodyJson = () => JSON.parse(last().body.toString());

await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const baseUrl = `http://127.0.0.1:${server.address().port}`;

const inits = [];
const recording = (input, init) => {
  inits.push(init);
  return fetch(input, init);
};
let tokens = 0;
const client = createClient({
  baseUrl: `${baseUrl}/`,
  token: async () => `secret-${++tokens}`,
  fetch: recording,
});

reply = json(user, 201);
assert.deepEqual(await client.createUser({ name: "Ada", role: "admin", password: "not declared" }), user);
assert.equal(last().method, "POST");
assert.equal(last().url, "/users");
assert.equal(last().headers["content-type"], "application/json");
assert.equal(last().headers.authorization, "Bearer secret-1");
assert.deepEqual(bodyJson(), { name: "Ada", role: "admin" });
assert.equal(inits.at(-1).credentials, "include");

reply = json([user]);
await client.listUsers({ page: null, tag: ["a b", "c&d=1"], active: false });
assert.equal(last().url, "/users?tag=a+b&tag=c%26d%3D1&active=false");
assert.equal(last().body.length, 0);
await client.listUsers();
assert.equal(last().url, "/users");

reply = json(user);
await client.getUser({ id: 7, tenant: "acme", verbose: true });
assert.equal(last().url, "/users/7?verbose=true");
assert.equal(last().headers["x-tenant-id"], "acme");
assert.ok(!requests.some((request) => request.url.includes("secret")));

reply = empty;
assert.equal(await client.deleteUser({ id: 7 }), undefined);
assert.equal(last().method, "DELETE");

reply = json(user);
await client.echo({ message: "hi" });
assert.equal(last().headers.authorization, undefined);

const problem = {
  type: "about:blank",
  title: "One or more fields are invalid",
  status: 400,
  errors: { name: ["too short"] },
};
reply = json(problem, 400, "application/problem+json");
await assert.rejects(client.updateUser({ id: 1, name: "a" }), (error) => {
  assert.ok(error instanceof ApiError);
  assert.equal(error.status, 400);
  assert.deepEqual(error.problem, problem);
  assert.equal(error.message, problem.title);
  return true;
});
assert.deepEqual(bodyJson(), { name: "a" });

reply = (outgoing) => {
  outgoing.writeHead(502, { "content-type": "text/html" });
  outgoing.end("<h1>bad gateway</h1>");
};
await assert.rejects(client.health(), (error) => error.status === 502 && error.problem.status === 502);

// What the answer said beside its body.
reply = (outgoing) => {
  outgoing.writeHead(429, { "content-type": "application/problem+json", "retry-after": "7" });
  outgoing.end(JSON.stringify({ status: 429 }));
};
await assert.rejects(client.health(), (error) => error.headers.get("Retry-After") === "7");
assert.equal(new ApiError(500, {}).headers.get("retry-after"), null);

const shaped = createShapedClient({ baseUrl });
const taken = { error: { code: "username_taken", message: "the username is taken" } };
reply = json(taken, 409);
await assert.rejects(shaped.createUser({ name: "a" }), (error) => {
  assert.ok(error instanceof ShapedError);
  assert.equal(error.status, 409);
  assert.equal(error.message, "HTTP 409");
  assert.deepEqual(error.body, taken);
  assert.equal("problem" in error, false);
  return true;
});
reply = (outgoing) => {
  outgoing.writeHead(502, { "content-type": "text/html" });
  outgoing.end("<h1>bad gateway</h1>");
};
await assert.rejects(
  shaped.health(),
  (error) =>
    error.status === 502 && error.body === undefined && error.headers.get("content-type") === "text/html",
);

const count = requests.length;
for (const symbol of ["", ".", ".."]) {
  await assert.rejects(client.watchPrices({ symbol })[Symbol.asyncIterator]().next(), TypeError);
}
await assert.rejects(client.deleteUser({}), TypeError);
assert.equal(requests.length, count);

reply = (outgoing) => {
  outgoing.writeHead(200);
  outgoing.end();
};
await client.login({ email: "a+b@example.com", remember: true });
assert.equal(last().headers["content-type"], "application/x-www-form-urlencoded;charset=UTF-8");
assert.equal(last().body.toString(), "email=a%2Bb%40example.com&remember=true");

reply = json({ order: 3 }, 202);
assert.deepEqual(await client.placeOrder({ item: "tea" }), { order: 3 });
const generated = last().headers["idempotency-key"];
assert.match(generated, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}$/);
await client.placeOrder({ item: "tea" });
assert.notEqual(last().headers["idempotency-key"], generated);
await client.placeOrder({ item: "tea" }, { idempotencyKey: "mine" });
assert.equal(last().headers["idempotency-key"], "mine");

reply = empty;
await client.saveSettings({ version: 2, theme: "dark", dry: true });
assert.equal(last().url, "/settings?dry=true");
assert.deepEqual(bodyJson(), { version: 2, theme: "dark" });

reply = (outgoing) => {
  outgoing.writeHead(200, { "content-type": "application/octet-stream" });
  outgoing.end(Buffer.from([1, 2, 3]));
};
const blob = await client.uploadAvatar({
  id: 7,
  caption: null,
  image: new File(["pixels"], "me.png", { type: "image/png" }),
  extras: [new File(["1"], "one.txt"), new Blob(["2"])],
  meta: { width: 3 },
  labels: ["x", "y"],
});
assert.deepEqual([...new Uint8Array(await blob.arrayBuffer())], [1, 2, 3]);
assert.equal(last().url, "/users/7/avatar");
assert.match(last().headers["content-type"], /^multipart\/form-data; boundary=/);
const form = await new Response(last().body, {
  headers: { "content-type": last().headers["content-type"] },
}).formData();
assert.equal(form.has("caption"), false);
assert.equal(form.has("id"), false);
assert.equal(form.get("image").name, "me.png");
assert.equal(form.get("image").type, "image/png");
assert.equal(await form.get("image").text(), "pixels");
assert.deepEqual(form.getAll("extras").map((file) => file.name), ["one.txt", "blob"]);
assert.equal(form.get("meta"), '{"width":3}');
assert.deepEqual(form.getAll("labels"), ["x", "y"]);

reply = async (outgoing) => {
  outgoing.writeHead(200, { "content-type": "text/event-stream" });
  const parts = [
    ": keep-alive\n\n",
    'event: price\r\nid: 1\r\ndata: {"symbol":"a",\r',
    '\ndata: "price":1}\r\n\r',
    '\nevent: price\ndata:{"symbol":"\u00e9","price":2}\n\n',
    'data: {"symbol":"c","price":3}\r\r',
    'data: {"never":"finished"}',
  ];
  for (const byte of Buffer.from(parts.join(""))) {
    outgoing.write(Buffer.from([byte]));
    await new Promise((resolve) => setImmediate(resolve));
  }
  outgoing.end();
};
const ticks = [];
for await (const tick of client.watchPrices({ symbol: "a b/c" })) ticks.push(tick);
assert.equal(last().url, "/prices/a%20b%2Fc/stream");
assert.deepEqual(ticks, [
  { symbol: "a", price: 1 },
  { symbol: "\u00e9", price: 2 },
  { symbol: "c", price: 3 },
]);

const endless = (outgoing) => {
  streamClosed = new Promise((resolve) => outgoing.on("close", resolve));
  outgoing.writeHead(200, { "content-type": "text/event-stream" });
  outgoing.write('data: {"symbol":"a","price":1}\n\n');
};
reply = endless;
for await (const tick of client.watchPrices({ symbol: "a" })) {
  assert.equal(tick.price, 1);
  break;
}
await streamClosed;

const controller = new AbortController();
await assert.rejects(async () => {
  for await (const _ of client.watchPrices({ symbol: "a" }, { signal: controller.signal })) {
    setImmediate(() => controller.abort());
  }
}, { name: "AbortError" });
await streamClosed;

reply = json({ title: "Forbidden", status: 403 }, 403, "application/problem+json");
await assert.rejects(
  client.watchPrices({ symbol: "a" })[Symbol.asyncIterator]().next(),
  (error) => error instanceof ApiError && error.status === 403,
);

for (const body of ["<h1>bad gateway</h1>", '{"title":"","detail":""}']) {
  const silent = createClient({ baseUrl, fetch: async () => new Response(body, { status: 502 }) });
  await assert.rejects(silent.health(), { message: "HTTP 502" });
}

reply = empty;
await createClient({ baseUrl }).deleteUser({ id: 1 });
assert.equal(last().headers.authorization, undefined);
await assert.rejects(
  createClient({ baseUrl, token: "a\nb" }).deleteUser({ id: 1 }),
  (error) => error instanceof TypeError && !error.message.includes("a\nb"),
);

const urls = [];
const hostile = createHostileClient({
  baseUrl: "",
  token: "t",
  fetch: async (input, init) => {
    urls.push([input, init]);
    return new Response("{}", { headers: { "content-type": "application/json" } });
  },
});
const methods = Object.keys(hostile);
assert.equal(methods.length, 9);
const breaking = methods.find((name) => name.startsWith("break"));
await hostile[breaking]({
  'id"': "../x",
  'q"`\n${x}*/': "v",
  'h"; globalThis.pwned = 1; //': "header value",
  "__proto__": "ignored by the literal",
});
const [url, init] = urls[0];
assert.ok(url.startsWith("/evil.example%5Ca%09b/"), url);
assert.ok(url.includes("/..%2Fx?"), url);
assert.equal(new URL(url, "https://api.example.com").host, "api.example.com");
assert.equal(init.headers.get("x-evil"), "header value");
assert.equal(init.headers.get("authorization"), "Bearer t");
assert.equal(init.body, "{}");
await hostile.inheritedParameters({ constructor: "c" });
assert.equal(urls.at(-1)[0], "/inherited/c");
assert.equal(urls.at(-1)[1].headers.has("x-inherited"), false);
await hostile.inheritedQuery();
assert.equal(urls.at(-1)[0], "/inherited/query");
await hostile.inheritedJson();
assert.equal(urls.at(-1)[1].body, "{}");
await hostile.sendAlias();
assert.equal(urls.at(-1)[1].body, "{}");
await hostile.inheritedForm({});
assert.equal(urls.at(-1)[1].body.toString(), "");
await hostile.inheritedUpload();
assert.deepEqual([...urls.at(-1)[1].body], []);
assert.equal(globalThis.pwned, undefined);
assert.equal(printed.length, 0);

reply = empty;
let asked = 0;
const keyed = createKeyedClient({
  baseUrl,
  token: "t",
  keys: {
    partner: async () => `partner-${++asked}`,
    legacy: "Legacy  raw",
    "tool.kit-1": "tool",
    'a"; globalThis.pwned = 1; //': "quoted",
  },
});
const sent = () => {
  const { authorization, "x-partner-key": partner } = last().headers;
  return { authorization, partner };
};

await keyed.open();
assert.deepEqual(sent(), { authorization: undefined, partner: undefined });
await keyed.partner();
assert.deepEqual(sent(), { authorization: undefined, partner: "partner-1" });
await keyed.either();
assert.deepEqual(sent(), { authorization: "Bearer t", partner: "partner-2" });
await keyed.either({ partnerKey: "from-the-call" });
assert.equal(sent().partner, "from-the-call");
assert.equal(asked, 2);
await keyed.legacy();
assert.equal(sent().authorization, "Bearer t");
await keyed.legacyOnly();
assert.equal(sent().authorization, "Legacy  raw");
await keyed.tools();
assert.equal(last().headers["x-tool-key"], "tool");
assert.equal(last().headers["x-quoted"], "quoted");
assert.equal(last().headers["x-text-key"], undefined);
assert.equal(last().url, "/tools");

let org = 6;
const inOrg = createKeyedClient({
  baseUrl,
  token: "t",
  keys: { partner: "p", "x-org-id": () => String(++org) },
});
const sentBody = () => {
  const { "content-type": type, "x-org-id": org } = last().headers;
  return { type, org, body: last().body.toString() };
};
await inOrg.replaceLogo({ id: 1, file: new File(["pixels"], "logo.png", { type: "image/png" }) });
assert.equal(`${last().method} ${last().url}`, "PUT /orgs/1/logo");
assert.deepEqual(sentBody(), { type: "image/png", org: "7", body: "pixels" });
await inOrg.replaceLogo({ id: 1, file: new Blob(["untyped"]) });
assert.deepEqual(sentBody(), { type: "image/png", org: "8", body: "untyped" });
await inOrg.scan({ page: new Blob(["page"], { type: "image/jpeg" }) });
assert.deepEqual(sentBody(), { type: "image/jpeg", org: "9", body: "page" });
await inOrg.scan({ page: new Blob(["untyped"]) });
assert.equal(sentBody().type, "application/octet-stream");
assert.equal(sent().partner, "p");
await inOrg.legacy();
assert.equal(sentBody().org, undefined);

await createKeyedClient({ baseUrl, keys: { legacy: "raw" } }).legacy();
assert.equal(sent().authorization, "raw");
for (const keys of [undefined, {}, { partner: "" }]) {
  await createKeyedClient({ baseUrl, keys }).partner();
  assert.equal(sent().partner, undefined);
}
const before = requests.length;
for (const partner of ["a\nb", "caf\u00e9"]) {
  await assert.rejects(createKeyedClient({ baseUrl, keys: { partner } }).partner(), {
    name: "TypeError",
    message: "the token has characters that a header cannot carry",
  });
}
assert.equal(requests.length, before);
assert.equal(globalThis.pwned, undefined);
assert.equal(printed.length, 0);

const elsewhere = [];
const second = createServer((incoming, outgoing) => {
  elsewhere.push(incoming.headers);
  empty(outgoing);
});
await new Promise((resolve) => second.listen(0, "127.0.0.1", resolve));
reply = (outgoing) => {
  outgoing.writeHead(307, { location: `http://127.0.0.1:${second.address().port}/` });
  outgoing.end();
};
const refused = {
  name: "TypeError",
  message:
    "a redirect was refused because the call sends a body or headers of its own: " +
    "set baseUrl to the address that answers",
};
const keys = { partner: "secret-key", legacy: "secret-raw" };

await assert.rejects(createKeyedClient({ baseUrl, keys }).partner(), refused);
await assert.rejects(createKeyedClient({ baseUrl, token: "t", keys }).either(), refused);
await assert.rejects(createKeyedClient({ baseUrl }).either({ partnerKey: "secret-key" }), refused);
await assert.rejects(createKeyedClient({ baseUrl, keys }).legacyOnly(), refused);
for (const call of [
  () => createClient({ baseUrl }).createUser({ name: "Ada", role: "admin" }),
  () => createClient({ baseUrl }).getUser({ id: 7, tenant: "acme" }),
  () => createClient({ baseUrl, token: "t" }).placeOrder({ item: "a" }, { idempotencyKey: "k" }),
]) {
  await assert.rejects(call(), refused);
}
assert.equal(elsewhere.length, 0);

for (const call of [
  () => createKeyedClient({ baseUrl }).partner(),
  () => createKeyedClient({ baseUrl, keys }).open(),
  () => createKeyedClient({ baseUrl, token: "t" }).either(),
  () => createKeyedClient({ baseUrl, token: "t", keys: { legacy: "secret-raw" } }).legacy(),
  () => createClient({ baseUrl, token: "t" }).deleteUser({ id: 1 }),
]) {
  const count = elsewhere.length;
  await call();
  assert.equal(elsewhere.length, count + 1);
  const { authorization, "x-partner-key": partner } = elsewhere.at(-1);
  assert.deepEqual({ authorization, partner }, { authorization: undefined, partner: undefined });
}

const following = (input, init) => fetch(input, { ...init, redirect: "follow" });
await createKeyedClient({ baseUrl, keys, fetch: following }).partner();
assert.equal(elsewhere.at(-1)["x-partner-key"], "secret-key");
await assert.rejects(createKeyedClient({ baseUrl: "http://127.0.0.1:1", keys }).partner(), {
  name: "TypeError",
  message: "fetch failed",
});
second.closeAllConnections();
second.close();

const subscribers = new Set();
const publish = (tick) => {
  for (const subscriber of subscribers) subscriber.write(`data: ${JSON.stringify(tick)}\n\n`);
};
const subscribe = (outgoing) => {
  streamClosed = new Promise((resolve) => outgoing.on("close", resolve));
  setTimeout(() => {
    subscribers.add(outgoing);
    outgoing.on("close", () => subscribers.delete(outgoing));
    outgoing.writeHead(200, { "content-type": "text/event-stream" });
    outgoing.flushHeaders();
  }, 50);
};
const watch = (options) => client.watchPrices({ symbol: "a" }, options);
const collect = async (stream, each = () => {}) => {
  const items = [];
  for await (const item of stream) {
    items.push(item);
    each();
  }
  return items;
};

reply = subscribe;
let asked_before = requests.length;
const watched = watch();
await watched.opened;
assert.equal(subscribers.size, 1);
publish({ symbol: "a", price: 9 });
for await (const tick of watched) {
  assert.equal(tick.price, 9);
  break;
}
await streamClosed;
assert.equal(requests.length, asked_before + 1);

reply = json({ title: "Unauthorized", status: 401 }, 401, "application/problem+json");
asked_before = requests.length;
const unwelcome = watch();
const reason = await unwelcome.opened.then(
  () => assert.fail("the stream opened"),
  (error) => error,
);
assert.ok(reason instanceof ApiError);
assert.equal(reason.status, 401);
await assert.rejects(collect(unwelcome), (error) => error === reason);
assert.equal(requests.length, asked_before + 1);
await assert.rejects(collect(watch()), (error) => error instanceof ApiError && error.status === 401);
void watch().opened;
await new Promise((resolve) => setTimeout(resolve, 100));

reply = subscribe;
for (const options of [undefined, { signal: new AbortController().signal }]) {
  const closing = watch(options);
  await closing.opened;
  publish({ symbol: "a", price: 1 });
  publish({ symbol: "a", price: 2 });
  assert.equal((await collect(closing, () => closing.close())).length, 1);
  await streamClosed;
}

const waiting = watch();
const items = collect(waiting);
await waiting.opened;
waiting.close();
assert.deepEqual(await items, []);
await streamClosed;

const unread = watch();
await unread.opened;
unread.close();
await streamClosed;
assert.deepEqual(await collect(unread), []);

const early = watch();
const answered = assert.rejects(early.opened, { name: "AbortError" });
early.close();
await answered;

asked_before = requests.length;
const unused = watch();
unused.close();
assert.deepEqual(await collect(unused), []);
await assert.rejects(unused.opened, { name: "AbortError" });
assert.equal(requests.length, asked_before);
assert.equal(printed.length, 0);

server.closeAllConnections();
server.close();
process.stdout.write("ok\n");
