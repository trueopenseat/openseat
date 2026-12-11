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

// What a state of a space says, in words.
function spaceStateWords(state: string): string {
  switch (state) {
    case "not_deployed":
      return "Nothing is deployed yet.";
    case "idle":
      return "Deployed. No instance runs; one starts on the next request.";
    case "starting":
      return "The first instance is starting.";
    case "serving":
      return "Serving.";
    case "at_capacity":
      return "Every slot is in use and no further instance may start.";
    case "crash_loop":
      return "Instances keep crashing. The Hub tries again later.";
    case "platform_changed":
      return "Its environment was built for another platform. Deploy it again.";
    default:
      return visible(cut(state.replace(/_/g, " "), 40));
  }
}

function words(state: string): string {
  return visible(cut(state.replace(/_/g, " "), 40));
}
