// Foreign text as the page shows it (design §6): control characters and
// characters that turn the text round are made visible, and what is long
// is cut. Nothing here makes markup.

const MARKS: { [code: number]: string } = {
  0x09: "␉",
  0x1b: "␛",
  0x7f: "␡",
};

// A visible mark for a character that must not act on the page.
function mark(code: number): string {
  const named = MARKS[code];
  if (named !== undefined) {
    return named;
  }
  if (code < 0x20) {
    return String.fromCharCode(0x2400 + code);
  }
  return "⟨" + code.toString(16) + "⟩";
}

function isBidiOrControl(code: number): boolean {
  return (
    code < 0x20 ||
    (code >= 0x7f && code <= 0x9f) ||
    code === 0x061c ||
    code === 0x200e ||
    code === 0x200f ||
    (code >= 0x202a && code <= 0x202e) ||
    (code >= 0x2066 && code <= 0x2069)
  );
}

function visible(text: string): string {
  let out = "";
  for (const ch of text) {
    const code = ch.codePointAt(0) ?? 0;
    out += isBidiOrControl(code) ? mark(code) : ch;
  }
  return out;
}

function cut(text: string, max: number): string {
  const chars = Array.from(text);
  return chars.length <= max ? text : chars.slice(0, max).join("") + "…";
}

const TIME = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2})/;

// An RFC 3339 time from the API, as the day and the second, in UTC.
function when(stamp: string | null | undefined): string {
  if (stamp === null || stamp === undefined) {
    return "";
  }
  const m = TIME.exec(stamp);
  return m === null ? visible(cut(stamp, 40)) : (m[1] ?? "") + " " + (m[2] ?? "") + " UTC";
}

// The same without the seconds, for a card or a row where space is short.
function whenShort(stamp: string | null | undefined): string {
  const full = when(stamp);
  return full.replace(/(\d\d:\d\d):\d\d UTC$/, "$1 UTC");
}

// What a state of a space says beyond the chip that names it: nothing for a
// state the chip says well enough (serving, failed), a sentence for the rest.
function spaceStateWords(state: string): string {
  switch (state) {
    case "not_deployed":
      return "Nothing is deployed yet.";
    case "idle":
      return "Deployed. No instance runs; one starts on the next request.";
    case "starting":
      return "The first instance is starting.";
    case "serving":
      return "";
    case "at_capacity":
      return "Every slot is in use and no further instance may start.";
    case "crash_loop":
      return "Instances keep crashing. The Hub tries again later.";
    case "platform_changed":
      return "Its environment was built for another platform. Deploy it again.";
    default:
      // The chip beside the words already names the state; say it once.
      return "";
  }
}

function words(state: string): string {
  return visible(cut(state.replace(/_/g, " "), 40));
}

// The states of a deployment that the Hub still cancels in.
const CANCELLABLE = ["queued", "converting", "planning", "restoring", "migrating", "starting"];
// The states a deployment ends in.
const ENDED = ["succeeded", "failed", "cancelled"];
// The state a deployment is in while a phase of it goes on.
const STATE_OF_PHASE = new Map([
  ["convert", "converting"],
  ["plan", "planning"],
  ["restore", "restoring"],
  ["migrate", "migrating"],
  ["start", "starting"],
  ["activate", "activating"],
]);

// A state in words. One this release does not know is shown by its name.
function stateWords(state: string): string {
  return state === "migrating" ? "migrating the database" : words(state);
}

// Why a deployment in this state is not cancelled.
function tooLateWords(state: string): string {
  return state === "activating"
    ? "It is too late to cancel it: it is activating."
    : "This dashboard does not know the state \"" + stateWords(state) + "\", so it cannot tell whether the deployment can still be cancelled.";
}

// A phase of a deployment, and what started a run, in words: the Hub's own
// but for a migration.
function stepWords(name: string): string {
  return name === "migrate" ? "database migration" : words(name);
}

// What a cancelled deployment leaves in the database, as the Hub says it in
// `deploy.cancelled`.
const PART_OF_A_MIGRATION = "A part of the changes may already be in the database, and the Hub does not undo them. The next deployment runs the migration again.";

// The question before a deployment is cancelled. `migrated`: its migration has
// succeeded.
function cancelQuestion(state: string, migrated: boolean): string {
  const question = "Cancel this deployment? Nothing of it is activated: the space goes on with what it serves now.";
  if (state === "migrating") {
    return question + " It is migrating the database. " + PART_OF_A_MIGRATION;
  }
  return migrated ? question + " The migration of this deployment succeeded, and its changes stay in the database." : question;
}

// The program of a version, in words: what it runs with, or was built with. Of
// one that was uploaded, `uploadedHash` has the hash.
function programWords(program: ProgramData | null | undefined, interpreter: string | null): string {
  switch (program?.kind) {
    case "built":
      return "Rust " + (program.toolchain ?? "of a version that is not known");
    case "elixir":
      return "Elixir " + (program.elixir ?? "of a version that is not known") + (program.otp ? ", Erlang/OTP " + program.otp : "");
    case "uploaded":
      return "Uploaded program";
    default:
      return interpreter ?? "";
  }
}

interface ProgramData {
  kind: string;
  toolchain?: string | null;
  elixir?: string | null;
  otp?: string | null;
  sha256?: string;
}

// The hash of an uploaded program, whole, or nothing for another program.
function uploadedHash(program: ProgramData | null | undefined): string {
  return program?.kind === "uploaded" ? visible(cut(program.sha256 ?? "", 64)) : "";
}

// The page of the documentation that explains the Hub's error codes. Each
// code has an entry whose anchor is the code without its dot (`auth.forbidden`
// is `authforbidden`), as GitHub and the site make them. `dev` is the
// documentation of the newest source; a release names its own version.
const TROUBLESHOOTING = "https://trueopenseat.github.io/openseat/dev/reference/troubleshooting/#";

// What a code of the Hub looks like: an area, a dot and a reason.
const CODE_FORM = /^[a-z0-9_]{1,40}\.[a-z0-9_]{1,40}$/;

function codeAnchor(code: string): string {
  return code.replace(".", "");
}

// What to do about a refusal, in a sentence that follows the Hub's message.
// One hint at most: by the code first, then by the status.
function hintFor(status: number, code: string): string | null {
  switch (code) {
    case "auth.fresh_signin_required":
      return "This needs a sign-in within the last 15 minutes. Sign in again, and you come back to this screen.";
    case "auth.review_required":
      return "This change needs a review, which this screen does not make.";
    case "review.object_changed":
      return "Someone changed it meanwhile. Open the screen again and make the change once more.";
    default:
      return status === 401 ? "Sign in again to go on." : null;
  }
}
