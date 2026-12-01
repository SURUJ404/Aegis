import { useEffect, useState } from "react";
import EngineApp from "./EngineApp";
import Terminal from "./Terminal";

/**
 * Two products, one bundle. `/engine` keeps the liquidity-engine dashboard that
 * existing tests and links point at; every other path opens the Trading
 * Terminal (the quant REST API front end).
 *
 * The unified single-binary deployment (Render/Docker) serves the Rust engine
 * API on the same origin (`/api/v1`) and has no Python quant API. In that case
 * the root opens the engine dashboard instead of the Terminal, so visitors do
 * not hit a dead `http://localhost:8000`. Build with `VITE_API_URL` to opt back
 * into the quant terminal in production.
 */
function currentPath(): string {
  return location.pathname.replace(/\/+$/, "") || "/";
}

export default function App() {
  const [path, setPath] = useState(currentPath);

  useEffect(() => {
    const sync = () => setPath(currentPath());
    window.addEventListener("popstate", sync);
    return () => window.removeEventListener("popstate", sync);
  }, []);

  const hasQuantApi = Boolean(import.meta.env.VITE_API_URL);
  const showEngine = path === "/engine" || (import.meta.env.PROD && !hasQuantApi);
  return showEngine ? <EngineApp /> : <Terminal />;
}
