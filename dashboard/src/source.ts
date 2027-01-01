// A space's Git source (stage 2b and 3a): where its code comes from when it is
// deployed from a repository. Shown with the state of following. Setting it
// is a strong review (the code a later deployment runs is chosen by it);
// removing it and turning following off are reviews of the first strength
// (design §5). No route of the API lets the dashboard's token do either
// itself.

interface SourceData {
  integration: string;
  repository: string;
  ref: string;
  path: string;
  set_by: string;
  set_at: string;
  follow: boolean;
  tried_commit?: string | null;
  tries?: number;
  tried_given_up?: boolean;
  stopped_reason?: string | null;
}

// Why following stopped, in the words the command line uses.
function stopWords(reason: string): string {
  switch (reason) {
    case "owner_lost_access":
      return "the person who set it up is disabled or can no longer deploy to the space";
    case "connection_missing":
      return "the person who set it up has no working connection to the integration";
    case "owner_inactive":
      return "the person who set it up has not signed in for longer than the Hub allows";
    case "superseded":
      return "a person rolled the space back or deployed a bundle";
    case "unfollowed":
      return "a person turned it off";
    default:
      return words(reason);
  }
}

async function sourceTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/source";
  const at = route("spaces", name, "source");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Git source"), holder, message);
  const change = can(space, "space.deploy");
  const form = change ? sourceForm(name, at, message) : null;
  try {
    const data = await call<SourceData>(path);
    if (stale(mine)) {
      return;
    }
    mount(
      holder,
      h(
        "dl",
        null,
        h("dt", null, "Integration"),
        h("dd", null, bdi(data.integration)),
        h("dt", null, "Repository"),
        h("dd", null, bdi(data.repository)),
        h("dt", null, "Ref"),
        h("dd", null, bdi(data.ref)),
        h("dt", null, "Directory"),
        h("dd", null, bdi(data.path)),
        h("dt", null, "Set by"),
        h("dd", null, bdi(data.set_by), " ", when(data.set_at)),
        ...(change ? [] : fact("Following", data.follow ? "On. " + FOLLOWS + " with the account of the person who set it." : "Off")),
        ...(data.follow || !data.stopped_reason ? [] : fact("Following stopped because", stopWords(data.stopped_reason))),
        h(
          "dt",
          null,
          "Last tried",
        ),
        h(
          "dd",
          null,
          data.tried_commit
            ? visible(cut(data.tried_commit, 12)) +
                ", " +
                String(data.tries ?? 0) +
                " time" +
                (data.tries === 1 ? "" : "s") +
                (data.tried_given_up ? "; following will not try it again" : "")
            : "Nothing yet",
        ),
      ),
      change ? followControl(name, at, data, message) : null,
      change
        ? h(
            "div",
            { class: "actions" },
            on(h("button", { type: "button" }, "Remove the source"), {
              click: () => {
                void reviewChange(name, { kind: "source_clear" }, at, message);
              },
            }),
          )
        : null,
      form,
    );
  } catch (e) {
    if (stale(mine)) {
      return;
    }
    if ((e as Partial<ApiFailure>).code === "source.not_set") {
      mount(
        holder,
        emptyState(
          "The space has no Git source.",
          ...(form !== null ? ["Set one here, or with ", command("openseat source set"), "."] : []),
        ),
        form,
      );
    } else {
      stopped(holder, e);
    }
  }
}

const FOLLOWS = "The Hub deploys whenever the branch or tag moves,";

// Whether the space follows its source. Turning it on is setting the same
// source again, by the person who asks: the Hub has no other way to it.
function followControl(name: string, at: string, data: SourceData, message: HTMLElement): HTMLElement {
  const { integration, repository, ref, path, follow } = data;
  return stateControl(
    "Following the branch or tag",
    "source-following",
    [
      ["on", "On", FOLLOWS + (follow ? " with the account of the person who set it." : " with your account. This sets the source again, in your name.")],
      ["off", "Off", "Nothing is deployed by itself."],
    ],
    follow ? "on" : "off",
    (value) => reviewChange(name, value === "off" ? { kind: "source_unfollow" } : { kind: "source_set", integration, repository, ref, path, follow: true }, at, message),
  );
}

// The form that sets a source. The integration is named, as on the command
// line (`openseat source set`): a GitHub or GitLab integration of kind user,
// to which you are connected.
function sourceForm(name: string, at: string, message: HTMLElement): HTMLElement {
  const integration = h("input", { type: "text", id: "source-integration", placeholder: "github", "aria-label": "Integration" });
  const repository = h("input", { type: "text", id: "source-repository", placeholder: "acme/site", "aria-label": "Repository" });
  const ref = h("input", { type: "text", id: "source-ref", placeholder: "main", "aria-label": "Branch or tag" });
  const where = h("input", { type: "text", id: "source-path", placeholder: ".", "aria-label": "Directory" });
  const follow = h("input", { type: "checkbox", id: "source-follow" });
  const review = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      const value = (el: HTMLElement): string => (el as HTMLInputElement).value.trim();
      if (value(integration) === "" || value(repository) === "" || value(ref) === "") {
        mount(message, "Give the integration, the repository and the branch or tag.");
        return;
      }
      const change: { kind: string; integration: string; repository: string; ref: string; path?: string; follow?: boolean } = {
        kind: "source_set",
        integration: value(integration),
        repository: value(repository),
        ref: value(ref),
      };
      if (value(where) !== "") {
        change.path = value(where);
      }
      if ((follow as HTMLInputElement).checked) {
        change.follow = true;
      }
      void reviewChange(name, change, at, message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Set the source"),
    h(
      "p",
      null,
      "Setting a source is agreed to on a page of the Hub, with your password and the name of the space typed. You need a working connection to the integration (Account pages).",
    ),
    h("div", { class: "field" }, h("label", null, "Integration ", integration)),
    h("div", { class: "field" }, h("label", null, "Repository ", repository)),
    h("div", { class: "field" }, h("label", null, "Branch or tag ", ref)),
    h("div", { class: "field" }, h("label", null, "Directory in the repository, empty for its root ", where)),
    h("div", { class: "field" }, h("label", null, follow, " Deploy whenever the branch or tag moves, with my account")),
    h("p", null, review),
  );
}
