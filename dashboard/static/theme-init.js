// Sets the colour scheme before the first paint, so a kept choice does not flash.
(function () {
  var root = document.documentElement;
  try {
    var t = localStorage.getItem("os-theme");
    if (t === "light" || t === "dark") root.setAttribute("data-theme", t);
  } catch (e) {}
  root.classList.add("js");
})();
