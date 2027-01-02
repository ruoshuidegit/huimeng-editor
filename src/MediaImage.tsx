import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useState, type ImgHTMLAttributes, type ReactNode } from "react";
import { registeredMediaUrl, registerMediaHandle } from "./editorTools";

type ImageSource = { base: string; token: string; path?: string | null };
const pending = new Map<string, Promise<string | null>>();

function requestHandle(source: string, path: string) {
  const active = pending.get(source);
  if (active) return active;
  const request = invoke<string | null>("editor_register_media_handle", { path })
    .finally(() => pending.delete(source));
  pending.set(source, request);
  return request;
}

// 只使用受控媒体句柄。换源立即丢弃上张图，注册缺失或过期时每个来源只重取一次。
export function useMediaImage({ base, token, path }: ImageSource) {
  const [state, setState] = useState<{ source: string; status: "retry" | "renewed" | "failed" }>();
  const source = JSON.stringify([base, token, path]);
  useEffect(() => {
    setState(previous => previous?.source === source ? previous : undefined);
  }, [source]);
  const status = state?.source === source ? state.status : undefined;
  const url = path && base && status !== "retry" && status !== "failed"
    ? registeredMediaUrl(base, token, path) : "";
  useEffect(() => {
    if (!path || !base || url || status === "failed" || status === "renewed") return;
    let active = true;
    requestHandle(source, path).then(handle => {
      if (!active) return;
      if (handle) registerMediaHandle(path, handle);
      setState({ source, status: handle ? "renewed" : "failed" });
    }).catch(() => { if (active) setState({ source, status: "failed" }); });
    return () => { active = false; };
  }, [base, path, source, status, url]);
  const onError = useCallback(() => {
    setState({ source, status: status === "renewed" ? "failed" : "retry" });
  }, [source, status]);
  const retry = () => setState({source, status: "retry"});
  return { url, onError, retry, failed: status === "failed" };
}

type Props = ImageSource & { fallback?: ReactNode } & Omit<ImgHTMLAttributes<HTMLImageElement>, "src" | "onError">;

export function MediaImage({ base, token, path, fallback = null, ...image }: Props) {
  const { url, onError } = useMediaImage({ base, token, path });
  return url ? <img key={url} {...image} src={url} onError={onError} /> : <>{fallback}</>;
}

export function ContactSheetImage({ base, token, path, number }: ImageSource & { path: string; number: number }) {
  const { url, onError, retry, failed } = useMediaImage({ base, token, path });
  const [ready, setReady] = useState("");
  function unavailable() {
    setReady("");
    onError();
  }
  function reveal() {
    void invoke("editor_reveal_path", { path }).catch(unavailable);
  }
  if (failed) return <div role="status">
    接触表 {number} 不可用，请检查文件或重新抽帧。
    <button type="button" className="hm-link-btn" onClick={retry}>重试接触表 {number}</button>
  </div>;
  if (!url) return <span>读取接触表…</span>;
  return <>
    <img key={url} src={url} alt={`9 宫格接触表 ${number}`} onClick={reveal}
      onLoad={() => setReady(url)} onError={unavailable} />
    {ready === url && <button type="button" className="hm-link-btn" onClick={reveal}>打开接触表 {number}</button>}
  </>;
}
