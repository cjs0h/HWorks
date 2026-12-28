//#standard
export interface Problem {
  type?: string;
  title?: string;
  status?: number;
  code?: string;
  detail?: string;
  errors?: { [field: string]: string[] };
}

//#end
export class ApiError extends Error {
  status: number;
  headers: Headers;
//#custom
  body: $ERROR | undefined;

  constructor(status: number, body?: $ERROR, headers: Headers = new Headers()) {
    super(`HTTP ${status}`);
    this.name = "ApiError";
    this.status = status;
    this.headers = headers;
    this.body = body;
  }
//#end
//#standard
  problem: Problem;

  constructor(status: number, problem: Problem, headers: Headers = new Headers()) {
    super(problem.detail || problem.title || `HTTP ${status}`);
    this.name = "ApiError";
    this.status = status;
    this.headers = headers;
    this.problem = problem;
  }
//#end
}

export interface ClientOptions {
  baseUrl: string;
  token?: string | (() => string | Promise<string>);
//#keys
  keys?: $KEYS;
//#end
  fetch?: typeof fetch;
}

export interface CallOptions {
  signal?: AbortSignal;
}

export interface IdempotentOptions extends CallOptions {
  idempotencyKey?: string;
}

export interface EventStream<T> extends AsyncIterable<T> {
  readonly opened: Promise<void>;
  close(): void;
}

interface Operation {
  method: string;
  path: (string | [string])[];
  query?: [string, string][];
  headers?: [string, string][];
  body?:
    | { as: "json" | "form" | "multipart"; only?: string[]; except?: string[] }
    | { as: "raw"; from: string; type: string };
  bearer?: boolean;
//#keys
  keys?: [string, string][];
//#end
  idempotent?: boolean;
}

function connect(options: ClientOptions, credentials?: "include") {
  const baseUrl = options.baseUrl.replace(/\/+$/, "");
  const transport: typeof fetch = options.fetch ?? ((input, init) => fetch(input, init));

  function read(source: object, name: string): unknown {
    if (Object.hasOwn(Object.prototype, name) && !Object.hasOwn(source, name)) return undefined;
    return (source as Record<string, unknown>)[name];
  }

  function values(value: unknown): unknown[] {
    const list: unknown[] = Array.isArray(value) ? value : [value];
    return list.filter((item) => item !== undefined && item !== null);
  }

  function text(value: unknown): string {
    return typeof value === "object" ? JSON.stringify(value) : String(value);
  }

  function segment(name: string, value: unknown): string {
    const part = value === undefined || value === null ? "" : text(value);
    if (part === "" || part === "." || part === "..") {
      throw new TypeError(`invalid value for the route parameter ${name}`);
    }
    return encodeURIComponent(part);
  }

  function address(operation: Operation, request: object): string {
    const path = operation.path
      .map((part) => (typeof part === "string" ? part : segment(part[0], read(request, part[0]))))
      .join("");
    const query = new URLSearchParams();
    for (const [name, property] of operation.query ?? []) {
      for (const value of values(read(request, property))) query.append(name, text(value));
    }
    const search = query.toString();
    return baseUrl + path + (search === "" ? "" : `?${search}`);
  }

  function encode(body: NonNullable<Operation["body"]>, request: object, headers: Headers): BodyInit {
    if (body.as === "raw") {
      const file = read(request, body.from) as Blob;
      headers.set("content-type", file.type || body.type);
      return file;
    }
    const entries: [string, unknown][] = body.only
      ? body.only.map((name): [string, unknown] => [name, read(request, name)])
      : Object.entries(request).filter(([name]) => !body.except?.includes(name));
    const present = entries.filter(([, value]) => value !== undefined);
    if (body.as === "json") {
      headers.set("content-type", "application/json");
      return JSON.stringify(Object.fromEntries(present));
    }
    const form = body.as === "form" ? new URLSearchParams() : new FormData();
    for (const [name, value] of present) {
      for (const item of values(value)) {
        if (form instanceof FormData && item instanceof Blob) form.append(name, item);
        else form.append(name, text(item));
      }
    }
    return form;
  }

  async function authorize(headers: Headers): Promise<void> {
    if (options.token === undefined || headers.has("authorization")) return;
    const token = typeof options.token === "function" ? await options.token() : options.token;
    if (!token) return;
    if (/[^\x20-\x7e]/.test(token.trim())) {
      throw new TypeError("the token has characters that a header cannot carry");
    }
    headers.set("authorization", `Bearer ${token.trim()}`);
  }

//#keys
  async function attach(keys: [string, string][], headers: Headers): Promise<boolean> {
    let attached = false;
    for (const [scheme, header] of keys) {
      if (headers.has(header)) continue;
      const source = read(options.keys ?? {}, scheme) as string | (() => string | Promise<string>) | undefined;
      const value = typeof source === "function" ? await source() : source;
      if (!value) continue;
      if (/[^\x20-\x7e]/.test(value.trim())) {
        throw new TypeError("the token has characters that a header cannot carry");
      }
      headers.set(header, value.trim());
      attached = true;
    }
    return attached;
  }

//#end
  const refusingRedirects: typeof fetch = async (input, init) => {
    try {
      return await transport(input, { ...init, redirect: "error" });
    } catch (error) {
      const cause = error instanceof Error ? error.cause : undefined;
      if (!(cause instanceof Error) || cause.message !== "unexpected redirect") throw error;
      const why = "a redirect was refused because the call sends a body or headers of its own";
      throw new TypeError(`${why}: set baseUrl to the address that answers`, { cause: error });
    }
  };

//#custom
  async function failure(response: Response): Promise<$ERROR | undefined> {
    try {
      return (await response.json()) as $ERROR;
    } catch {
      return undefined;
    }
  }
//#end
//#standard
  async function failure(response: Response): Promise<Problem> {
    try {
      const body: unknown = await response.json();
      if (typeof body === "object" && body !== null && !Array.isArray(body)) return body as Problem;
    } catch {}
    return { type: "about:blank", title: response.statusText, status: response.status };
  }
//#end

  async function send(operation: Operation, input: unknown, given?: IdempotentOptions): Promise<Response> {
    const request = Object(input) as object;
    const url = address(operation, request);
    const headers = new Headers();
    for (const [name, property] of operation.headers ?? []) {
      for (const value of values(read(request, property))) headers.append(name, text(value));
    }
    if (operation.idempotent) {
      headers.set("Idempotency-Key", given?.idempotencyKey ?? crypto.randomUUID());
    }
    const body = operation.body ? encode(operation.body, request, headers) : null;
    if (operation.bearer) await authorize(headers);
    let sends = body !== null;
//#keys
    if (await attach(operation.keys ?? [], headers)) sends = true;
//#end
    headers.forEach((_, name) => {
      sends ||= name !== "authorization";
    });
    const response = await (sends ? refusingRedirects : transport)(url, {
      method: operation.method,
      headers,
      body,
      signal: given?.signal ?? null,
      ...(credentials ? { credentials } : {}),
    });
    if (!response.ok) {
      throw new ApiError(response.status, await failure(response), response.headers);
    }
    return response;
  }

  async function* messages<T>(response: Response, closed: AbortSignal): AsyncGenerator<T> {
    if (!response.body) return;
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let data: string[] = [];
    try {
      while (true) {
        const { done, value } = await reader.read();
        buffer += done ? decoder.decode() : decoder.decode(value, { stream: true });
        const lines = buffer.split(done ? /\r\n|\r|\n/ : /\r\n|\r(?!$)|\n/);
        buffer = lines.pop() ?? "";
        for (const line of lines) {
          if (closed.aborted) return;
          if (line === "") {
            if (data.length > 0) yield JSON.parse(data.join("\n")) as T;
            data = [];
          } else if (line === "data" || line.startsWith("data:")) {
            data.push(line.slice(5).replace(/^ /, ""));
          }
        }
        if (done) return;
      }
    } finally {
      await reader.cancel().catch(() => {});
    }
  }

  function subscribe<T>(operation: Operation, request: unknown, given?: IdempotentOptions): EventStream<T> {
    const closing = new AbortController();
    const signal = given?.signal ? AbortSignal.any([given.signal, closing.signal]) : closing.signal;
    const connect = () => send(operation, request, { ...given, signal });
    let first: Promise<Response> | undefined;
    let opened: Promise<void> | undefined;
    let taken = false;

    async function* iterate(): AsyncGenerator<T> {
      if (closing.signal.aborted) return;
      try {
        const pending = taken ? connect() : (first ??= connect());
        taken = true;
        const response = await pending;
        yield* messages<T>(response, closing.signal);
      } catch (error) {
        if (!closing.signal.aborted) throw error;
      }
    }

    return {
      get opened() {
        if (!opened) {
          opened = (first ??= connect()).then(() => {});
          opened.catch(() => {});
        }
        return opened;
      },
      close: () => closing.abort(),
      [Symbol.asyncIterator]: iterate,
    };
  }

  return {
    async json<T>(operation: Operation, request: unknown, given?: IdempotentOptions): Promise<T> {
      const response = await send(operation, request, given);
      return (await response.json()) as T;
    },
    async empty(operation: Operation, request: unknown, given?: IdempotentOptions): Promise<void> {
      const response = await send(operation, request, given);
      await response.body?.cancel();
    },
    async blob(operation: Operation, request: unknown, given?: IdempotentOptions): Promise<Blob> {
      const response = await send(operation, request, given);
      return response.blob();
    },
    events: subscribe,
  };
}
