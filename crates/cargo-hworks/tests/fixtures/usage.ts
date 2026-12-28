import { ApiError, createClient } from "./api.ts";
import type { Client, EventStream, PriceTick, User } from "./api.ts";

export async function use(client: Client): Promise<void> {
  const user: User = await client.createUser({ name: "a", role: "admin" });
  await client.listUsers();
  await client.listUsers({ tag: ["a"], page: null }, { signal: new AbortController().signal });
  await client.uploadAvatar({ id: user.id, image: new Blob(), extras: [new File([], "a")] });
  await client.placeOrder({ item: "a" }, { idempotencyKey: "k" });
  await client.health();
  await client.attachFiles({ files: [new Blob(), new File([], "a")] });
  await client.uploadBundle({ cover: new Blob(), sheets: [new File([], "a")] });
  for await (const tick of client.watchPrices({ symbol: "a" })) {
    const typed: PriceTick = tick;
    void typed;
  }
  const ticks: EventStream<PriceTick> = client.watchPrices({ symbol: "a" });
  const iterable: AsyncIterable<PriceTick> = ticks;
  const opened: Promise<void> = ticks.opened;
  await opened;
  ticks.close();
  void iterable;
  // @ts-expect-error only event streams can be closed
  client.listUsers().close();
  await client.saveShape({ type: "circle", radius: 1 });
  await client.saveShape({ type: "labelled", text: "a" });
  await client.saveSettings({ version: 1, theme: "dark" });

  // @ts-expect-error role is required
  await client.createUser({ name: "a" });
  // @ts-expect-error role is a closed set
  await client.createUser({ name: "a", role: "root" });
  // @ts-expect-error the key is made by the client, not part of the request
  await client.placeOrder({ item: "a", "Idempotency-Key": "k" });
  // @ts-expect-error only idempotent methods take a key
  await client.echo({ message: "a" }, { idempotencyKey: "k" });
  // @ts-expect-error a symbol is required
  client.watchPrices({});
}

export function status(error: unknown): number | undefined {
  return error instanceof ApiError ? error.status : undefined;
}

export function wait(error: ApiError): number {
  return Number(error.headers.get("retry-after") ?? 1);
}

export const made = [new ApiError(500, {}), new ApiError(429, {}, new Headers({ "retry-after": "5" }))];

export const client: Client = createClient({ baseUrl: "http://localhost", token: async () => "t" });
export const plain: Client = createClient({ baseUrl: "", token: "t", fetch });
