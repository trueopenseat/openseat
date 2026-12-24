// The person's own API tokens (`#/tokens`), read only: what each was given,
// and, when it is asked for, what it gives now. Tokens are made and revoked on
// the Hub's account page or with the command line. The Hub leaves the
// dashboard's own token out of the list.

interface TokenRow {
  id: string;
  label: string;
  // The legacy words among the entries: all there is from an older Hub.
  scopes: string[];
  // The scope as it was written, a role by its name now.
  entries?: string[];
  // `connect` works only with the clients of Posit Connect.
  form?: string;
  expires_at: string;
  last_used_at: string | null;
}

// What one entry gives now.
interface EntryGives {
  entry: string;
  // Of what the entry gives, what the account holds; ["*"] for `admin`.
  held: string[];
  // At most 100 names, and the number of the others.
  spaces: string[];
  spaces_more: number;
}

function givesNow({ entry, held, spaces, spaces_more: more }: EntryGives): HTMLElement {
  const places = more > 0 ? [...spaces, `${more} not named here`] : spaces;
  const what = held[0] === "*" ? "Everything you may do" : held.join(", ") || "Nothing now";
  return h(
    "li",
    null,
    h("span", { class: "nm" }, bdi(entry)),
    // Room for a hundred names of the longest.
    h("p", { class: "help" }, visible(cut(what + (places[0] ? ". Spaces: " + places.join(", ") : ""), 9000))),
  );
}

// The whole list, page after page: a person has few tokens.
async function myTokens(after: string): Promise<TokenRow[]> {
  const { items, next } = await call<Page<TokenRow>>("/api/v1/tokens?limit=200" + after);
  return next === null ? items : [...items, ...(await myTokens("&after=" + encodeURIComponent(next)))];
}

async function tokensScreen(mine: number): Promise<void> {
  // Fills a part of the screen, or says there why it could not. A part of a
  // screen the person has left is no longer on the page.
  const fill = (place: HTMLElement, content: Promise<HTMLElement>): Promise<unknown> => {
    mount(place, h("p", { "aria-busy": "true" }, "Loading."));
    return content.then(
      (made) => mount(place, made),
      (e: unknown) => stale(mine) || stopped(place, e),
    );
  };
  const nowPart = ({ id, label }: TokenRow): HTMLElement => {
    const place = h("div", { "aria-live": "polite" });
    // Asked each time it is opened, so that it says what is true then. The
    // click comes before the part opens or closes.
    const summary = on(h("summary", { "aria-label": "What it can do now: " + visible(cut(label, 60)) }, "What it can do now"), {
      click: () =>
        void (part.hasAttribute("open") || fill(place, call<{ gives: EntryGives[] }>("/api/v1/tokens/" + id).then(({ gives }) => h("ul", null, ...gives.map(givesNow))))),
    });
    const part = h("details", null, summary, place);
    return part;
  };
  const holder = h("div", null);
  mount(
    root(),
    h("h1", null, "Tokens"),
    holder,
    h("p", null, "Make and revoke tokens on the ", link(getHubOrigin() + "/auth/account", "account page"), " or with ", command("openseat tokens"), ". The dashboard's own token is not listed."),
  );
  await fill(
    holder,
    myTokens("").then((tokens) =>
      tokens[0]
        ? table(
            ["Label", "Scope", "Last used", "Expires"],
            tokens.map((t) => [
              h("div", null, bdi(t.label), t.form === "connect" ? " (for Posit Connect)" : null),
              h("div", null, h("ul", null, ...(t.entries?.length ? t.entries : t.scopes).map((entry) => h("li", null, bdi(entry)))), nowPart(t)),
              whenShort(t.last_used_at) || "Never",
              whenShort(t.expires_at),
            ]),
          )
        : emptyState("You have no API tokens."),
    ),
  );
}
