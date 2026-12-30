import { RefreshCw } from "lucide-preact";

export function RetryButton({ retry, label }: { retry: () => void; label: string }) {
  return <button type="button" onClick={retry}><RefreshCw aria-hidden="true"/>{label}</button>;
}
