const count = document.getElementById("count");
count.textContent = "0";
document.getElementById("increment").addEventListener("click", () => {
    const next = Number(count.textContent) + 1;
    count.textContent = next > 0 ? String(next) : "0";
});
