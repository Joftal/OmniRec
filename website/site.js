const dialog = document.querySelector("dialog");
const menu = document.querySelector(".menu");
const nav = document.querySelector("nav");

function setMenu(open) {
  menu.setAttribute("aria-expanded", String(open));
  nav.classList.toggle("open", open);
}
menu.addEventListener("click", () => {
  const open = !nav.classList.contains("open");
  setMenu(open);
  if (open) nav.querySelector("a").focus({ preventScroll: true });
});
document.addEventListener("click", event => {
  if (!menu.contains(event.target)) setMenu(false);
});
document.addEventListener("keydown", event => {
  if (event.key === "Escape" && nav.classList.contains("open")) {
    setMenu(false);
    menu.focus();
  }
});
document.querySelectorAll("[data-get]").forEach(button =>
  button.addEventListener("click", () => dialog.showModal()));
dialog.querySelector(".close").addEventListener("click", () => dialog.close());
dialog.addEventListener("click", event => {
  if (event.target !== dialog) return;
  const box = dialog.getBoundingClientRect();
  if (event.clientX < box.left || event.clientX > box.right ||
      event.clientY < box.top || event.clientY > box.bottom) dialog.close();
});

const platforms = [...document.querySelectorAll(".platform-list button")];
const support = document.querySelector(".support-info");
document.querySelectorAll("[data-platform]").forEach(link => {
  link.addEventListener("click", () => {
    const key = link.dataset.platform;
    for (const platform of platforms) {
      const selected = platform.dataset.platform === key;
      platform.setAttribute("aria-pressed", String(selected));
      if (selected) support.querySelector("code").textContent = "https://" + platform.dataset.url;
    }
    support.querySelector("small").textContent = key === "soop"
      ? "支持监控、录制和导入关注。SOOP 暂不支持弹幕采集、回放及字幕导出。"
      : "支持监控、录制、导入关注和弹幕采集。";
  });
});

const studio = document.querySelector(".studio");
const machine = studio.querySelector(".machine");
const hero = document.querySelector(".hero");
const intro = document.querySelector(".intro");
const copy = document.querySelector(".feature-copy");
const compact = matchMedia("(max-width: 900px)");
const still = matchMedia("(prefers-reduced-motion: reduce)");
const clamp = value => Math.max(0, Math.min(1, value));
const ease = value => value * value * (3 - 2 * value);
let pending = false;
let tiltX = 0;
let tiltY = 0;

function layout() {
  pending = false;
  const mobile = compact.matches;
  const progress = clamp(window.scrollY / hero.offsetHeight);
  const move = still.matches ? Number(progress >= .5) : ease(clamp((progress - .12) / .76));
  const turn = still.matches ? 0 : move;
  const shift = mobile ? 0 : hero.offsetWidth * (.233 - .47 * move);
  const lift = mobile ? 0 : -4 * (1 - move) - 4 * Math.sin(move * Math.PI);
  studio.style.setProperty("--shift", shift + "px");
  studio.style.setProperty("--lift", lift + "%");
  studio.style.setProperty("--cable", mobile ? 1 : clamp(1 - move * 3));
  machine.style.setProperty("--z", (mobile ? -5 : -4.5 + turn * 8.5) + "deg");
  machine.style.setProperty("--y", (mobile ? -13 : -20 + turn * 33 + tiltY) + "deg");
  machine.style.setProperty("--x", (mobile ? 14 : 20 - turn * 10 + tiltX) + "deg");
  intro.style.opacity = mobile ? 1 : clamp(1.2 - progress * 2.6);
  copy.style.opacity = mobile ? 1 : clamp((progress - .55) * 2.85);
  intro.style.pointerEvents = intro.style.opacity === "0" ? "none" : "";
  copy.style.pointerEvents = copy.style.opacity === "0" ? "none" : "";
}
function update() {
  if (!pending) requestAnimationFrame(layout);
  pending = true;
}
window.addEventListener("scroll", update, { passive: true });
window.addEventListener("resize", update);
still.addEventListener("change", update);
window.addEventListener("pointermove", event => {
  if (still.matches || compact.matches || event.pointerType !== "mouse" || window.scrollY > innerHeight * 2) return;
  tiltX = (event.clientY / innerHeight - .5) * -5;
  tiltY = (event.clientX / innerWidth - .5) * 7;
  update();
});
layout();
