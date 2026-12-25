// Uses the generated client against the running application, as a web page would.
import { ApiError, createClient } from "./api.js";

declare const process: { env: Record<string, string | undefined> };

function check(ok: boolean, what: string): void {
  if (!ok) throw new Error(what);
}

const baseUrl = process.env["BASE_URL"] ?? "";
let token = "";
const api = createClient({ baseUrl, token: () => token });
const credentials = { email: "web@example.com", password: "correct horse battery" };

const user = await api.registerUser({ name: "Web", ...credentials });
check(user.email === credentials.email, "registered");

const first = await api.login(credentials);
token = first.access_token;
const profile = await api.getUserProfile({ id: user.id });
check(profile.role === "member" && !profile.has_avatar, "a protected endpoint");

const second = await api.refreshToken({
  user_id: first.user_id,
  refresh_token: first.refresh_token,
});
check(second.refresh_token !== first.refresh_token, "refreshed");
token = second.access_token;

const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]);
const avatar = await api.uploadAvatar({ id: user.id, image: new Blob([png]) });
check(avatar.size === png.length, "uploaded");
const stored = await api.getAvatar({ id: user.id });
check(stored.size === png.length, "served back");

const sent = await api.resendWelcomeMail({ id: user.id }, { idempotencyKey: "once" });
const again = await api.resendWelcomeMail({ id: user.id }, { idempotencyKey: "once" });
check(sent.job_id === again.job_id, "queued once");

try {
  await api.listUsers();
  check(false, "a member may not list");
} catch (error) {
  check(error instanceof ApiError && error.status === 403, "403 for a member");
}

const admin = await api.login({
  email: process.env["ADMIN_EMAIL"] ?? "",
  password: process.env["ADMIN_PASSWORD"] ?? "",
});
token = admin.access_token;
const page = await api.listUsers({ per_page: 10 });
check(page.total === 2 && page.users.some((u) => u.id === user.id), "listed");

const events = api.watchUsers();
await events.opened;
await api.deleteUser({ id: user.id });
for await (const notice of events) {
  check(notice.change === "deleted" && notice.user_id === user.id, "streamed");
  break;
}
events.close();

console.log("ok");
