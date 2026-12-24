// The Roles screens (Administration): a stub, filled by the change that builds
// them. `rest` is what follows `#/admin/roles` in the address: nothing for the
// list, or a role's kind and name.
async function rolesScreen(_mine: number, body: HTMLElement, _rest: string[]): Promise<void> {
  mount(body, h("h2", null, "Roles"), h("p", null, "Not built yet."));
}
