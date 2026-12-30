import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import LocalEditor from "./LocalEditor";

const view = new URLSearchParams(window.location.search).get("view");
const isSettings = view === "settings";
document.documentElement.classList.toggle("local-editor-mode", !isSettings);

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {isSettings ? <App /> : <LocalEditor />}
  </React.StrictMode>,
);
