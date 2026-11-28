import { render } from "preact";
import { App } from "./app.tsx";
import { apply, initialChoice } from "./theme.ts";
import "./styles.css";

// resolve the theme before the first paint (no inline script, CSP-friendly)
apply(initialChoice());

const el = document.getElementById("app");
if (el) render(<App />, el);
