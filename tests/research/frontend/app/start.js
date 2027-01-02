
// The start (FE-12): reads the address of the module from the page, starts it,
// and says so in the page when it cannot.
(async () => {
  const meta = document.querySelector('meta[name="openseat-wasm"]');
  try {
    if (typeof WebAssembly !== "object" || meta === null) {
      throw new Error("no WebAssembly");
    }
    await __wbg_init({ module_or_path: meta.getAttribute("content") });
    start();
  } catch (error) {
    const view = document.getElementById("view");
    if (view !== null) {
      const note = document.createElement("p");
      note.id = "not-started";
      note.textContent = "The dashboard could not start: this browser does not run WebAssembly here.";
      view.replaceChildren(note);
    }
    throw error;
  }
})();
