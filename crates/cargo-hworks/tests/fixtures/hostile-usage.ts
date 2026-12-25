import type { Client } from "./hostile.ts";

export async function use(client: Client): Promise<void> {
  await client.inheritedQuery();
  await client.inheritedQuery({});
  await client.inheritedParameters({ constructor: "c" });
  await client.inheritedJson();
  await client.inheritedJson({});
  await client.sendAlias();
  await client.sendAlias({});
  await client.inheritedForm({});
  await client.inheritedUpload({});
  await client.inheritedUpload({ constructor: new Blob() });

  // @ts-expect-error the path field is still required
  await client.inheritedParameters({});
  // @ts-expect-error the widened type does not take other values
  await client.inheritedQuery({ constructor: 1 });
}
