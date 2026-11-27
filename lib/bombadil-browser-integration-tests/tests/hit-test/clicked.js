document.addEventListener("click", (event) => {
  const target = event.composedPath()[0].closest("button, a");
  if (!target) return;
  target.textContent = "clicked";
  target.disabled = true;
});
