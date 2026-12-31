import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { subscribeActivity, windowActive } from "../../lib/windowActivity";
import { monitorFrame, useMonitorFrame, usePlatformImage, type PreviewKind } from "../../lib/platformImage";

const watchers = new WeakMap<Element, (visible: boolean) => void>();
let observer: IntersectionObserver | undefined;

type Props = {
  platform: string;
  url: string | null | undefined;
  kind: PreviewKind;
  className: string;
  style?: CSSProperties;
  fallback?: ReactNode;
  cacheOnly?: boolean;
};

/** 所有滚动容器共享观察器。进入视口才订阅选路、签发地址并加载，离屏停止续签。 */
export default function PlatformPreview({ className, style, ...props }: Props) {
  const ref = useRef<HTMLSpanElement>(null);
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    const element = ref.current;
    if (!element || !props.url || props.cacheOnly) {
      setVisible(false);
      return;
    }
    let inRange = typeof IntersectionObserver === "undefined";
    let timer: ReturnType<typeof setTimeout> | undefined;
    const update = () => {
      clearTimeout(timer);
      if (!inRange || !windowActive()) {
        setVisible(false);
      } else if (props.kind === "detail") {
        setVisible(true);
      } else {
        // 快速滚过的行不申请地址。详情直接展示，列表停留 90ms 再开始加载。
        timer = setTimeout(() => setVisible(inRange && windowActive()), 90);
      }
    };
    const stop = subscribeActivity(update);
    if (inRange) update();
    else {
      observer ??= new IntersectionObserver((entries) => {
        for (const entry of entries) watchers.get(entry.target)?.(entry.isIntersecting);
      }, { rootMargin: "160px 0px" });
      watchers.set(element, next => { inRange = next; update(); });
      observer.observe(element);
    }
    return () => {
      clearTimeout(timer);
      stop();
      observer?.unobserve(element);
      watchers.delete(element);
    };
  }, [props.kind, Boolean(props.url), props.cacheOnly]);
  const fallback = props.url && monitorFrame(props.platform, props.url, props.kind)
    ? <CachedFrame platform={props.platform} url={props.url} kind={props.kind} fallback={props.fallback} />
    : props.fallback;
  return (
    <span ref={ref} className={`relative block shrink-0 overflow-hidden ${className}`} style={style}>
      {!props.cacheOnly && visible && props.url ? <VisiblePreview key={JSON.stringify([props.platform, props.kind, props.url])} {...props} fallback={fallback} /> : fallback}
    </span>
  );
}

// 预览和正式列表首帧共用同一份像素。冷图仍等视口稳定后才签发。
function CachedFrame({ platform, url, kind, fallback }: Pick<Props, "platform" | "kind" | "fallback"> & { url: string }) {
  const frame = useMonitorFrame(platform, url, kind);
  const ref = useRef<HTMLCanvasElement>(null);
  useLayoutEffect(() => {
    if (frame) ref.current?.getContext("2d")?.drawImage(frame, 0, 0);
  }, [frame]);
  if (!frame) return <>{fallback}</>;
  return <canvas ref={ref} width={frame.width} height={frame.height} aria-hidden className="h-full w-full object-cover" />;
}

function VisiblePreview({ platform, url, kind, fallback }: Omit<Props, "className" | "style">) {
  const src = usePlatformImage(platform, url, kind);
  if (!src) return <>{fallback}</>;
  return <PreviewImage src={src} fallback={fallback} />;
}

// 同一图片的短期地址变化时，让浏览器保留已绘制内容，换源或选路失效则重新挂载。
function PreviewImage({ src, fallback }: { src: string; fallback: ReactNode }) {
  const [loaded, setLoaded] = useState(false);
  const [failed, setFailed] = useState("");
  if (failed === src) return <>{fallback}</>;
  return (
    <>
      {!loaded && fallback}
      <img
        alt=""
        src={src}
        draggable={false}
        referrerPolicy="no-referrer"
        decoding="async"
        onLoad={() => setLoaded(true)}
        onError={() => setFailed(src)}
        className={`absolute inset-0 h-full w-full object-cover ${loaded ? "" : "opacity-0"}`}
      />
    </>
  );
}
