import { StrictMode, useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";
import { adoptToken, hasToken } from "./api";
import { Agents, Health, History, Settings } from "./pages/More";
import { Overview } from "./pages/Overview";
import { RunPage } from "./pages/RunPage";
import "./styles.css";

const PAGES = { "": ["Overview", Overview], history: ["History", History], agents: ["Agents", Agents], health: ["Health", Health], settings: ["Settings", Settings] } as const;

const subscribe = (changed: () => void) => {
  addEventListener("hashchange", changed);
  return () => removeEventListener("hashchange", changed);
};

function App() {
  const [page = "", id] = useSyncExternalStore(subscribe, () => location.hash).replace(/^#\/?/, "").split("/");
  if (!hasToken()) {
    return <main className="locked"><h1>Agent Router</h1><p>Open the complete address printed by <code>router serve</code>. It contains the key to this session.</p></main>;
  }
  const Page = page in PAGES ? PAGES[page as keyof typeof PAGES][1] : undefined;
  return (
    <>
      <nav aria-label="Main">
        <a className="brand" href="#/"><img src="/icon.svg" alt="" width="24" height="24" />Agent Router</a>
        {Object.entries(PAGES).map(([key, [label]]) => <a key={key} href={`#/${key}`} aria-current={page === key ? "page" : undefined}>{label}</a>)}
      </nav>
      <main>{page === "runs" && id ? <RunPage key={id} id={id} /> : Page ? <Page /> : <h1>Page not found</h1>}</main>
    </>
  );
}

adoptToken();
createRoot(document.getElementById("root")!).render(<StrictMode><App /></StrictMode>);
