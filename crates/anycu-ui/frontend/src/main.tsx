import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";
import { CurtainApp } from "./components/CurtainApp";
import { DashboardApp } from "./components/DashboardApp";
import { HudApp } from "./components/HudApp";
import type { DashboardTab } from "./types";

const params = new URLSearchParams(window.location.search);
const view = params.get("view") ?? "dashboard";
const rawTab = params.get("tab");
const initialTab: DashboardTab =
  rawTab === "permissions" ||
  rawTab === "targets" ||
  rawTab === "mcp" ||
  rawTab === "overview"
    ? rawTab
    : "overview";

if (view === "hud") {
  document.documentElement.classList.add("hud-window");
} else if (view === "curtain") {
  document.documentElement.classList.add("curtain-window");
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    {view === "hud" ? (
      <HudApp />
    ) : view === "curtain" ? (
      <CurtainApp />
    ) : (
      <DashboardApp initialTab={initialTab} />
    )}
  </StrictMode>
);
