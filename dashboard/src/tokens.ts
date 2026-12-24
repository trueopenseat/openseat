// The person's own API tokens (`#/tokens`): a stub, filled by the change that
// builds the list.
async function tokensScreen(_mine: number): Promise<void> {
  mount(root(), h("h1", null, "Tokens"), h("p", null, "Not built yet."));
}
