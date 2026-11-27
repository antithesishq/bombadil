// A clicked button's container stops scrolling, so that the run spends its
// actions on the containers that are left.
document.addEventListener("click", (event) => {
  const button = event.composedPath()[0].closest("button");
  if (!button) return;
  button.textContent = "clicked";
  button.disabled = true;
  const scroller = button.closest(".scroller") ?? document.documentElement;
  scroller.style.overflow = "hidden";
});
