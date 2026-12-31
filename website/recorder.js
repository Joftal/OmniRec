(() => {
  const machine = document.querySelector(".machine");
  const display = machine.querySelector(".display");
  const channels = [...display.querySelectorAll(".channels button")];
  const readout = display.querySelector(".readout strong");
  const counter = display.querySelector(".readout time");
  const note = display.querySelector(".message");
  const play = machine.querySelector('[data-key="play"]');
  const record = machine.querySelector(".record");
  const number = document.querySelector(".channel-tuner b");
  const steps = [...document.querySelectorAll(".step button")];
  const helper = document.querySelector(".demo-note span");
  const names = channels.map(button => button.getAttribute("aria-label"));
  const hints = {
    auto: "试按红色录制键，切换模拟录制状态",
    split: "点选画面，切换单路与四路视图",
    replay: "按下暂停键，冻结画面和弹幕",
    library: "选择一段录像，点击画面返回列表",
  };

  // Closely spaced faces keep the curved edge solid at the two viewing angles.
  const shell = machine.querySelector(".shell");
  for (let i = 25; i >= 1; i--) {
    const rim = document.createElement("div");
    rim.className = i === 15 || i === 16 ? "rim seam" : "rim";
    rim.style.transform = `translateZ(${-i * 7 / 25}em)`;
    shell.before(rim);
  }

  for (let i = 0; i < 29; i++) {
    const bar = document.createElement("i");
    bar.style.animationDelay = `-${i * .21}s`;
    bar.style.animationDuration = `${.35 + (i * 13 % 17) * .034}s`;
    bar.style.height = `${40 + Math.sin(i * .39) ** 2 * 60}%`;
    display.querySelector(".meter").append(bar);
  }

  const comments = [
    "刚好赶上！", "好美啊", "现场感拉满", "这帧可以做壁纸", "来了来了",
    "这也太清晰了吧", "前排留念", "好喜欢这个色调", "已经开始录了", "太治愈了",
  ];
  comments.forEach((text, i) => {
    const line = document.createElement("span");
    line.textContent = text;
    line.style.top = `${23 + (i % 5) * 11}%`;
    line.style.animationDelay = `-${(i % 5) * 2.23 + (i >= 5 ? 6 : 0)}s`;
    display.querySelector(".comments").append(line);
  });

  let channel = 0;
  let mode = "auto";
  let expanded = false;
  let playing = true;
  let recording = true;
  let elapsed = 756;
  let replayed = 36;
  let timeout;
  const label = (button, value) => {
    button.setAttribute("aria-label", value);
    button.title = value;
  };

  function clearMessage() {
    clearTimeout(timeout);
    note.classList.remove("visible");
    note.textContent = "";
  }

  function announce(text) {
    clearTimeout(timeout);
    note.textContent = text;
    note.classList.add("visible");
    timeout = setTimeout(clearMessage, 1450);
  }

  function showTime() {
    const seconds = mode === "auto" ? elapsed : replayed;
    counter.textContent = new Date(seconds * 1000).toISOString().slice(11, 19);
  }

  function render() {
    const live = mode === "auto";
    const recordingNow = live && recording;
    const browsing = mode === "library" && !expanded;
    const grid = !expanded && (mode === "split" || mode === "library");
    machine.dataset.mode = mode;
    machine.classList.toggle("grid", grid);
    machine.classList.toggle("paused", !playing);
    machine.classList.toggle("recording", recordingNow);
    channels.forEach((button, i) => {
      button.classList.toggle("selected", i === channel);
      const action = grid ? "查看" + names[i] :
        mode === "split" ? "返回四路分屏" : mode === "library" ? "返回媒体库" :
        (playing ? "暂停" : "播放") + names[i];
      label(button, action);
    });
    number.textContent = String(channel + 1).padStart(2, "0");
    readout.textContent = recordingNow ? "REC" : live || mode === "split" ? "LIVE" : "回放";
    counter.hidden = !recordingNow && (live || mode === "split");
    showTime();
    label(play, browsing ? "播放选中的录像" : playing ? "暂停预览" : "继续预览");
    play.querySelector("use").setAttribute("href", playing && !browsing ? "#pause" : "#play");
    label(record, recordingNow ? "停止模拟录制" : "开始模拟录制");
    helper.textContent = hints[mode];
  }

  function selectMode(step) {
    mode = step.getAttribute("aria-controls");
    steps.forEach(item => {
      const current = item === step;
      item.setAttribute("aria-expanded", String(current));
      document.getElementById(item.getAttribute("aria-controls")).inert = !current;
    });
    clearMessage();
    expanded = false;
    playing = true;
    replayed = 36;
    render();
  }

  function changeChannel(direction) {
    channel = (channel + direction + channels.length) % channels.length;
    if (mode === "library") expanded = true;
    playing = true;
    replayed = 0;
    render();
    announce(names[channel]);
  }

  function togglePlaying() {
    if (mode === "library" && !expanded) {
      expanded = true;
      replayed = 0;
      playing = true;
      render();
      return;
    }
    playing = !playing;
    render();
    if (!playing) announce(mode === "auto" && recording ? "预览暂停 · 仍在录制" : "预览已暂停");
    else clearMessage();
  }

  function toggleRecording() {
    if (mode !== "auto") {
      selectMode(steps[0]);
      recording = false;
    }
    recording = !recording;
    if (recording) {
      elapsed = 0;
      playing = true;
    }
    render();
    announce(recording ? "模拟录制已开始" : "模拟录制已停止");
  }

  // Keep the chosen explanation beneath the sticky preview on short phones.
  const stepsPanel = document.querySelector(".steps");
  steps.forEach(step => step.addEventListener("click", async () => {
    if (step.getAttribute("aria-expanded") === "true") {
      step.setAttribute("aria-expanded", "false");
      document.getElementById(mode).inert = true;
      return;
    }
    selectMode(step);
    if (!matchMedia("(max-width: 900px) and (min-height: 521px)").matches) return;
    await Promise.allSettled(stepsPanel.getAnimations({ subtree: true }).map(animation => animation.finished));
    if (step.getAttribute("aria-expanded") !== "true") return;
    const rect = step.closest(".step").getBoundingClientRect();
    const top = document.querySelector(".stage").getBoundingClientRect().bottom;
    if (rect.top < top) window.scrollBy(0, rect.top - top - 8);
    else if (rect.bottom > innerHeight) window.scrollBy(0, rect.bottom - innerHeight + 12);
  }));
  channels.forEach((button, i) => button.addEventListener("click", () => {
    if (mode === "auto" || mode === "replay") return togglePlaying();
    clearMessage();
    channel = i;
    expanded = !expanded;
    playing = true;
    replayed = 0;
    render();
  }));
  document.querySelectorAll("[data-step]").forEach(button => {
    button.addEventListener("click", () => changeChannel(Number(button.dataset.step)));
  });
  machine.querySelector('[data-key="prev"]').addEventListener("click", () => changeChannel(-1));
  machine.querySelector('[data-key="next"]').addEventListener("click", () => changeChannel(1));
  play.addEventListener("click", togglePlaying);
  record.addEventListener("click", toggleRecording);
  setInterval(() => {
    if (mode === "auto" && recording) elapsed++;
    if (mode !== "auto" && playing) replayed++;
    if (!document.hidden) showTime();
  }, 1000);
  render();
})();
