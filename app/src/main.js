import { mount } from "svelte";
import "./vendor/dockview.css";
import "./app.css";
import App from "./App.svelte";
import Popout from "./Popout.svelte";
import PanelWindow from "./PanelWindow.svelte";
import SearchWindow from "./SearchWindow.svelte";
import AiChatWindow from "./AiChatWindow.svelte";
import DictWindow from "./DictWindow.svelte";
import DictEntryWindow from "./DictEntryWindow.svelte";
import RawWindow from "./RawWindow.svelte";
import { initSettings } from "./lib/settings.svelte.js";

initSettings();

// the main window, or a reading tab popped out into its own window
const params = new URLSearchParams(location.search);
const popout = params.get("popout");
const panel = params.get("panel");
const searchWin = params.get("search");
const aiChatWin = params.get("aichat");
const dictWin = params.get("dict");
const dictEntryWin = params.get("dictentry");
const rawWin = params.get("raw");
function safeParseParam(raw) {
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" ? parsed : null;
  } catch {
    return null;
  }
}

const dictEntryInfo = safeParseParam(dictEntryWin);
const dictInfo = safeParseParam(dictWin);
const rawInfo = safeParseParam(rawWin);
const aiChatInfo = safeParseParam(aiChatWin);
const searchInfo = safeParseParam(searchWin);
const popoutInfo = safeParseParam(popout);

const target = document.getElementById("app");
if (dictEntryInfo) {
  mount(DictEntryWindow, { target, props: { info: dictEntryInfo } });
} else if (dictInfo) {
  mount(DictWindow, { target, props: { info: dictInfo } });
} else if (rawInfo) {
  mount(RawWindow, { target, props: { info: rawInfo } });
} else if (aiChatInfo) {
  mount(AiChatWindow, { target, props: { info: aiChatInfo } });
} else if (searchInfo) {
  mount(SearchWindow, { target, props: { info: searchInfo } });
} else if (popoutInfo) {
  mount(Popout, { target, props: { info: popoutInfo } });
} else if (panel) {
  mount(PanelWindow, { target, props: { kind: panel } });
} else {
  mount(App, { target });
}
