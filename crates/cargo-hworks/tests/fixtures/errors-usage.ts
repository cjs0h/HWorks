import { ApiError, createClient } from "./errors.ts";
import type { ErrorBody } from "./errors.ts";

const api = createClient({ baseUrl: "" });

export async function create(name: string): Promise<string> {
  try {
    await api.createUser({ name });
    return "created";
  } catch (error) {
    if (!(error instanceof ApiError)) throw error;
    const status: number = error.status;
    const wait: string | null = error.headers.get("retry-after");
    if (wait !== null) return `${status} in ${wait} s`;
    const body: ErrorBody | undefined = error.body;
    // @ts-expect-error an answer without JSON has no body
    error.body.error;
    // @ts-expect-error the standard shape is not that of this document
    error.problem;
    return body ? `${status} ${body.error.code}: ${body.error.message}` : "unknown";
  }
}
