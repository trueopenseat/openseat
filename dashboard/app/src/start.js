
// The start: reads the address of the module from the page, starts it, and
// shows a note of the page's own HTML when it cannot. It makes no text.
(async () => {
  const shows = (id, yes) => {
    const element = document.getElementById(id);
    if (element !== null) {
      element.hidden = !yes;
    }
  };
  const stopped = (note) => {
    shows("view", false);
    shows(note, true);
  };
  const meta = document.querySelector('meta[name="openseat-wasm"]');
  if (typeof WebAssembly !== "object") {
    stopped("no-wasm");
    return;
  }
  shows("loading", true);
  try {
    await __wbg_init({ module_or_path: meta.getAttribute("content") });
    start();
  } catch (error) {
    stopped("no-start");
    throw error;
  }
})();
