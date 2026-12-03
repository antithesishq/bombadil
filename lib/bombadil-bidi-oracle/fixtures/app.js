
let count = 0;
const value = document.getElementById("value");

document.getElementById("count").addEventListener("click", () => {
  count += 1;
  if (count % 2 === 0) {
    value.textContent = `${count} (even)`;
  } else {
    value.textContent = `${count} (odd)`;
  }
});

document.getElementById("push").addEventListener("click", () => {
  history.pushState({}, "", `?count=${count}`);
});

document.getElementById("warn").addEventListener("click", () => {
  console.warn("warned", count, { count });
});
