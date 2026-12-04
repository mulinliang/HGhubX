import { Button, SegmentedControl, Surface } from "../../shared/ui/ios/controls";
import { Toggle } from "../../shared/ui/ui";
import { IBoltF, IClock, IClose, IDownload, IExpand } from "../../shared/ui/icons";
import { tr } from "../../shared/i18n";

const RATES = [0.5, 0.75, 1, 1.25, 1.5, 2];

type DownloadState = { state: "downloading" | "done" | "error"; percent: number | null; message?: string };

export function PlaybackSettingsPanel({ rate, onRate, preferHevc, onPreferHevc, portraitFit, onPortraitFit, onClose, canDownload, download, onDownload, onCancelDownload }: {
  rate: number;
  onRate: (rate: number) => void;
  preferHevc: boolean;
  onPreferHevc: (on: boolean) => void;
  portraitFit: "contain" | "cover";
  onPortraitFit: (fit: "contain" | "cover") => void;
  onClose: () => void;
  canDownload?: boolean;
  download?: DownloadState;
  onDownload?: () => void;
  onCancelDownload?: () => void;
}) {
  return <div className="playback-settings-sheet">
    <header className="playback-settings-header">
      <h2>{tr("播放设置")}</h2>
      <Button aria-label={tr("关闭播放设置")} className="ios-icon-button" onClick={onClose}><IClose size={18} /></Button>
    </header>
    <div className="playback-settings-list">
      <Surface className="ios-setting-group playback-settings-group">
        <div className="ios-settings-row playback-setting-row">
          <span className="ios-setting-icon"><IBoltF size={16} /></span>
          <div className="flex-1 min-w-0">
            <div className="text-[14px] text-on">{tr("优先高清")}</div>
            <div className="text-[12px] text-mut">{tr("开启后默认高清，关闭后默认标清")}</div>
          </div>
          <Toggle desktop on={preferHevc} onChange={onPreferHevc} label={tr("优先高清")} />
        </div>
        <div className="ios-settings-row playback-setting-row">
          <span className="ios-setting-icon"><IExpand size={16} /></span>
          <div className="flex-1 min-w-0">
            <div className="text-[14px] text-on">{tr("画面尺寸")}</div>
            <div className="text-[12px] text-mut">{tr("竖屏观看横版视频时生效（全屏除外）")}</div>
          </div>
          <SegmentedControl className="playback-setting-size" aria-label={tr("画面尺寸")} activeIndex={portraitFit === "contain" ? 0 : 1}>
            <Button aria-pressed={portraitFit === "contain"} onClick={() => onPortraitFit("contain")}>{tr("适应")}</Button>
            <Button aria-pressed={portraitFit === "cover"} onClick={() => onPortraitFit("cover")}>{tr("铺满")}</Button>
          </SegmentedControl>
        </div>
        <div className="ios-settings-row playback-setting-row playback-setting-rate-row">
          <span className="ios-setting-icon"><IClock size={16} /></span>
          <div className="flex-1 min-w-0">
            <div className="text-[14px] text-on">{tr("倍速")}</div>
            <div className="text-[12px] text-mut">{tr("立即应用到当前视频")}</div>
          </div>
          <SegmentedControl className="playback-setting-rates" aria-label={tr("播放倍速")} activeIndex={RATES.indexOf(rate)}>
            {RATES.map(value => <Button key={value} aria-pressed={rate === value} aria-label={tr("倍速 {0} 倍", value)} onClick={() => onRate(value)}>{value}×</Button>)}
          </SegmentedControl>
        </div>
        {onDownload && (
          <div className="ios-settings-row playback-setting-row">
            <span className="ios-setting-icon"><IDownload size={16} /></span>
            <div className="flex-1 min-w-0">
              <div className="text-[14px] text-on">{tr("下载视频")}</div>
              <div className="text-[12px] text-mut break-all">
                {download?.state === "downloading" ? tr("下载中 {0}%", download.percent ?? 0)
                  : download?.state === "done" ? tr("已保存到 {0}", download.message ?? "")
                    : download?.state === "error" ? tr("下载失败：{0}", download.message ?? "")
                      : tr("保存到本机后即可离线播放")}
              </div>
            </div>
            {download?.state === "downloading"
              ? <Button onClick={onCancelDownload}>{tr("取消")}</Button>
              : <Button onClick={onDownload} disabled={!canDownload}>{tr("下载")}</Button>}
          </div>
        )}
      </Surface>
    </div>
  </div>;
}
