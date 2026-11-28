// 与应用图标一致的矢量 Logo
import { useId } from "react";

const CURSOR_PATH =
  "M 476 422 C 476 410 490 406 498 414 L 784 676 C 794 685 788 700 774 700 L 648 700 L 712 838 C 716 846 712 856 704 860 L 652 884 C 644 888 634 884 630 876 L 566 738 L 494 804 C 484 812 468 806 468 792 L 468 428 Z";

export function Logo({ size = 28 }: { size?: number }) {
  const uid = useId();
  const bg = `${uid}-bg`;
  const cyanSweep = `${uid}-cyan`;
  const topGlow = `${uid}-glow`;
  const rim = `${uid}-rim`;
  const wingL = `${uid}-wingL`;
  const wingR = `${uid}-wingR`;
  const clip = `${uid}-clip`;

  return (
    <svg width={size} height={size} viewBox="0 0 1024 1024" aria-hidden>
      <defs>
        <linearGradient id={bg} x1="0.08" y1="0.04" x2="0.92" y2="0.96">
          <stop offset="0" stopColor="#0099FF" />
          <stop offset="0.48" stopColor="#0066FF" />
          <stop offset="1" stopColor="#003ED6" />
        </linearGradient>
        <radialGradient id={cyanSweep} cx="0.14" cy="0.88" r="0.82">
          <stop offset="0" stopColor="#00F0FF" stopOpacity="0.72" />
          <stop offset="0.48" stopColor="#00C8FF" stopOpacity="0.28" />
          <stop offset="1" stopColor="#0099FF" stopOpacity="0" />
        </radialGradient>
        <radialGradient id={topGlow} cx="0.26" cy="0.12" r="0.72">
          <stop offset="0" stopColor="#7CEEFF" stopOpacity="0.42" />
          <stop offset="0.52" stopColor="#38B6FF" stopOpacity="0.12" />
          <stop offset="1" stopColor="#0066FF" stopOpacity="0" />
        </radialGradient>
        <linearGradient id={rim} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#FFFFFF" stopOpacity="0.58" />
          <stop offset="0.48" stopColor="#99ECFF" stopOpacity="0.24" />
          <stop offset="1" stopColor="#60A5FA" stopOpacity="0.42" />
        </linearGradient>
        <linearGradient id={wingL} x1="0" y1="0" x2="0.4" y2="1">
          <stop offset="0" stopColor="#FFFFFF" />
          <stop offset="1" stopColor="#EEF7FF" />
        </linearGradient>
        <linearGradient id={wingR} x1="0" y1="0" x2="1" y2="1">
          <stop offset="0" stopColor="#D4ECFF" />
          <stop offset="1" stopColor="#A6D5FF" />
        </linearGradient>
        <clipPath id={clip}>
          <path d={CURSOR_PATH} />
        </clipPath>
      </defs>
      <rect x="32" y="32" width="960" height="960" rx="224" fill={`url(#${bg})`} />
      <rect x="32" y="32" width="960" height="960" rx="224" fill={`url(#${cyanSweep})`} />
      <rect x="32" y="32" width="960" height="960" rx="224" fill={`url(#${topGlow})`} />
      <rect x="39" y="39" width="946" height="946" rx="217" fill="none" stroke={`url(#${rim})`} strokeWidth="16" />
      <g fill="none" stroke="#fff" strokeLinecap="round">
        <path d="M 328 462 A 154 154 0 0 1 516 274" strokeWidth="52" strokeOpacity="0.98" />
        <path d="M 224 490 A 262 262 0 0 1 544 170" strokeWidth="52" strokeOpacity="0.62" />
      </g>
      <g clipPath={`url(#${clip})`}>
        <rect x="440" y="390" width="380" height="520" fill={`url(#${wingL})`} />
        <polygon points="476,418 820,418 820,910 676,910 572,684" fill={`url(#${wingR})`} />
      </g>
    </svg>
  );
}
