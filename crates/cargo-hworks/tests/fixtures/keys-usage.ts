import { createClient } from "./keys.ts";
import type { Client, ClientOptions } from "./keys.ts";

export const all: Client = createClient({
  baseUrl: "",
  token: "t",
  keys: { partner: "p", legacy: async () => "l", "tool.kit-1": () => "k", toString: "s" },
});
export const none: Client = createClient({ baseUrl: "", keys: {} });
export const omitted: Client = createClient({ baseUrl: "" });
export const inOrg: Client = createClient({ baseUrl: "", keys: { "x-org-id": () => "7" } });
export const sent: Promise<void> = inOrg.replaceLogo({ id: 7, file: new File([], "logo.png") });
export const some: ClientOptions = { baseUrl: "", keys: { partner: "p" } };

// @ts-expect-error not a scheme of this document
createClient({ baseUrl: "", keys: { other: "x" } });
// @ts-expect-error the body is a file
inOrg.scan({ page: "text" });
// @ts-expect-error the body is required
inOrg.scan({});
// @ts-expect-error the organisation goes with every call, not with one
inOrg.scan({ page: new Blob(), "x-org-id": "7" });
// @ts-expect-error the bearer scheme takes the token
createClient({ baseUrl: "", keys: { bearer: "x" } });
// @ts-expect-error a scheme without a usable header takes no key
createClient({ baseUrl: "", keys: { broken: "x" } });
// @ts-expect-error a key is text
createClient({ baseUrl: "", keys: { partner: 1 } });
