import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import { DataRootGate } from "./components/Features/Onboarding/DataRootGate";
import "./shell.css";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <DataRootGate>
      <App />
    </DataRootGate>
  </StrictMode>,
);
