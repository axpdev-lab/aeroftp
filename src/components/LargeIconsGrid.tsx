// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * LargeIconsGrid - Large icon view mode for file browsing
 *
 * Displays files as large icons (64-96px) with thumbnails for images,
 * similar to Finder's icon view or Windows Explorer's Large Icons.
 */

import React, { useCallback, useMemo, useRef } from 'react';
import { TID, type GuiPanelId } from '../utils/testIds';
import { VirtuosoGrid } from 'react-virtuoso';
import { Lock, LockOpen } from 'lucide-react';
import { ImageThumbnail } from './ImageThumbnail';
import { signatureOf } from '../utils/thumbnailCache';
import { DecryptingText } from './DecryptingText';
import type { LocalFile } from '../types';
import { useTranslation } from '../i18n';

/** Encryption lock state for an archive card icon, shared with the list-view padlock. */
export type ArchiveLock = { encrypted: boolean; weak: boolean } | null;

const IMAGE_EXTENSIONS = /\.(jpg|jpeg|png|gif|svg|webp|bmp|ico)$/i;

/** Minimum item count before enabling virtualization. */
const VIRTUALIZE_THRESHOLD = 100;

/**
 * Height of every card of the virtualized grid. VirtuosoGrid measures the first
 * card it renders and takes all rows to be that tall. With a taller row and a
 * shorter one near the same scroll position, each measure moved the first card
 * to the other row, and the view shook without end (issue 1801). It holds the
 * tallest card the folder can have: the icon, or a thumbnail if there is an
 * image, two lines of name, the size and, where the panel has it, the
 * same-name badge.
 */
const cardHeight = (withImages: boolean, withBadge: boolean) =>
  `calc(${(withImages ? 10.1875 : 8.1875) + (withBadge ? 0.125 : 0)}rem + ${withBadge ? 28 : 16}px)`;

interface LargeIconsGridProps {
  files: LocalFile[];
  selectedFiles: Set<string>;
  currentPath: string;
  panelKey: GuiPanelId;
  /**
   * True when these entries live on the connected remote. The grid is used for
   * both panels, and it used to pass `isRemote={false}` to every thumbnail
   * regardless — so on the remote panel each preview asked the local filesystem
   * for a remote path, failed, and fell back to a generic icon. Large Icons over
   * a cloud drive could not show a picture at all (discussion #347).
   */
  isRemote?: boolean;
  /** Cache scope for thumbnails, e.g. the session id. See `thumbnailCache`. */
  thumbnailScope?: string;
  onFileClick: (file: LocalFile, event: React.MouseEvent) => void;
  onFileDoubleClick: (file: LocalFile) => void;
  onNavigateUp: () => void;
  isAtRoot: boolean;
  getFileIcon: (fileName: string, isDirectory: boolean) => { icon: React.ReactNode; color: string };
  getFolderUpIcon?: () => { icon: React.ReactNode; color: string };
  onContextMenu: (event: React.MouseEvent, file?: LocalFile) => void;
  // Drag and drop
  onDragStart?: (e: React.DragEvent, file: LocalFile) => void;
  onDragOver?: (e: React.DragEvent, file: LocalFile) => void;
  onDrop?: (e: React.DragEvent, file: LocalFile) => void;
  onDragLeave?: (e: React.DragEvent) => void;
  onDragEnd?: (e: React.DragEvent) => void;
  dragOverTarget: string | null;
  // Inline rename
  inlineRename: { path: string; name: string; isRemote: boolean } | null;
  onInlineRenameChange: (value: string) => void;
  onInlineRenameCommit: () => void;
  onInlineRenameCancel: () => void;
  // Formatters
  formatBytes: (bytes: number) => string;
  showFileExtensions?: boolean;
  // Proactive encrypted-archive lock overlay (local panel): per-file lock state,
  // reusing the same detection cache as the list-view padlock. Null disables it.
  archiveLockOf?: (file: LocalFile) => ArchiveLock;
  lockedLabel?: string;
  unlockedLabel?: string;
  // Opt-in same-name privacy hint (remote crypt panel): true when this entry's
  // plaintext name recurs at another path in the active encrypted vault.
  sameNameLeakOf?: (file: LocalFile) => boolean;
  sameNameLeakLabel?: string;
  sameNameLeakTooltip?: string;
  // AeroCrypt overlay decryption animation (remote panel only): scramble names
  // while the unlock is in flight. When `decrypting` flips false the decrypted
  // names paint immediately (no reveal "puff").
  decrypting?: boolean;
}

// --- Individual file card (memoized) ---

interface LargeIconCardProps {
  file: LocalFile;
  isSelected: boolean;
  isDragOver: boolean;
  currentPath: string;
  panelKey: GuiPanelId;
  isRemote?: boolean;
  thumbnailScope?: string;
  getFileIcon: LargeIconsGridProps['getFileIcon'];
  onFileClick: LargeIconsGridProps['onFileClick'];
  onFileDoubleClick: LargeIconsGridProps['onFileDoubleClick'];
  onContextMenu: LargeIconsGridProps['onContextMenu'];
  onDragStart?: (e: React.DragEvent, file: LocalFile) => void;
  onDragOver?: (e: React.DragEvent, file: LocalFile) => void;
  onDrop?: (e: React.DragEvent, file: LocalFile) => void;
  onDragLeave?: (e: React.DragEvent) => void;
  onDragEnd?: (e: React.DragEvent) => void;
  inlineRename: LargeIconsGridProps['inlineRename'];
  onInlineRenameChange: LargeIconsGridProps['onInlineRenameChange'];
  onInlineRenameCommit: LargeIconsGridProps['onInlineRenameCommit'];
  onInlineRenameCancel: LargeIconsGridProps['onInlineRenameCancel'];
  formatBytes: (bytes: number) => string;
  showFileExtensions?: boolean;
  decrypting?: boolean;
  cardIndex?: number;
  lock?: ArchiveLock;
  lockedLabel?: string;
  unlockedLabel?: string;
  sameNameLeak?: boolean;
  sameNameLeakLabel?: string;
  sameNameLeakTooltip?: string;
  /** Set in the virtualized grid, where every card has the same height. */
  height?: string;
}

const LargeIconCard = React.memo<LargeIconCardProps>(({
  file,
  isSelected,
  isDragOver,
  currentPath,
  panelKey,
  isRemote,
  thumbnailScope,
  getFileIcon,
  onFileClick,
  onFileDoubleClick,
  onContextMenu,
  onDragStart,
  onDragOver,
  onDrop,
  onDragLeave,
  onDragEnd,
  inlineRename,
  onInlineRenameChange,
  onInlineRenameCommit,
  onInlineRenameCancel,
  formatBytes,
  showFileExtensions = true,
  decrypting = false,
  cardIndex = 0,
  lock = null,
  lockedLabel,
  unlockedLabel,
  sameNameLeak = false,
  sameNameLeakLabel,
  sameNameLeakTooltip,
  height,
}) => {
  const renameRef = useRef<HTMLInputElement>(null);
  const isRenaming = inlineRename?.path === file.path;
  const isImage = IMAGE_EXTENSIONS.test(file.name);
  const animateName = decrypting && file.name !== '..';

  const handleClick = useCallback((e: React.MouseEvent) => {
    onFileClick(file, e);
  }, [file, onFileClick]);

  const handleDoubleClick = useCallback(() => {
    onFileDoubleClick(file);
  }, [file, onFileDoubleClick]);

  const handleContextMenu = useCallback((e: React.MouseEvent) => {
    onContextMenu(e, file);
  }, [file, onContextMenu]);

  const handleDragStart = useCallback((e: React.DragEvent) => {
    onDragStart?.(e, file);
  }, [file, onDragStart]);

  const handleDragOver = useCallback((e: React.DragEvent) => {
    onDragOver?.(e, file);
  }, [file, onDragOver]);

  const handleDrop = useCallback((e: React.DragEvent) => {
    if (file.is_dir) onDrop?.(e, file);
  }, [file, onDrop]);

  const handleRenameKeyDown = useCallback((e: React.KeyboardEvent) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      onInlineRenameCommit();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      onInlineRenameCancel();
    }
  }, [onInlineRenameCommit, onInlineRenameCancel]);

  const tooltip = `${file.name}\n${file.size !== null ? formatBytes(file.size) : ''}\n${file.modified || ''}`.trim();

  const cardClasses = [
    'flex flex-col items-center p-3 rounded-lg cursor-pointer transition-colors select-none',
    isDragOver && file.is_dir
      ? 'bg-green-600/20 ring-1 ring-green-400'
      : isSelected
        ? 'bg-blue-600/20 ring-1 ring-blue-500/50'
        : 'hover:bg-gray-700/30',
    height ? 'overflow-hidden' : '',
  ].join(' ');

  // Render the icon/thumbnail area
  const renderIcon = () => {
    if (file.is_dir) {
      return getFileIcon(file.name, true).icon;
    }
    if (isImage) {
      // `file.path` is what the backend was given when the entry was listed.
      // Rebuilding it from `currentPath` with a forward slash produced a path
      // that was merely usually right — and on Windows a mixed-separator one.
      const imagePath = file.path
        || (currentPath === '/' ? `/${file.name}` : `${currentPath}/${file.name}`);
      return (
        <ImageThumbnail
          path={imagePath}
          name={file.name}
          fallbackIcon={
            <div className="flex items-center justify-center" style={{ width: 96, height: 96 }}>
              {getFileIcon(file.name, false).icon}
            </div>
          }
          isRemote={isRemote}
          signature={signatureOf(file.size, file.modified)}
          cacheScope={thumbnailScope}
          // `object-contain`: Large Icons is the view a user switches to in
          // order to see the picture, so cropping its edges away defeats it.
          className="w-24 h-24 object-contain rounded-lg"
        />
      );
    }
    const { icon } = getFileIcon(file.name, false);
    return <div className="flex items-center justify-center" style={{ width: 64, height: 64 }}>{icon}</div>;
  };

  return (
    <div
      data-testid={TID.fileRow}
      data-panel={panelKey}
      data-file-card
      data-file-name={file.name}
      data-file-index={cardIndex}
      className={cardClasses}
      style={height ? { height } : undefined}
      title={tooltip}
      draggable={file.name !== '..' && !isRenaming}
      onClick={handleClick}
      onDoubleClick={handleDoubleClick}
      onContextMenu={handleContextMenu}
      onDragStart={handleDragStart}
      onDragOver={handleDragOver}
      onDrop={handleDrop}
      onDragLeave={onDragLeave}
      onDragEnd={onDragEnd}
    >
      {/* Icon / Thumbnail */}
      <div className={`relative flex items-center justify-center ${isImage && !file.is_dir ? 'w-24 h-24' : 'w-16 h-16'}`}>
        {renderIcon()}
        {lock && (
          <span className="absolute bottom-0 right-0 rounded-full bg-white/90 dark:bg-gray-900/90 p-0.5 shadow-sm ring-1 ring-black/5 dark:ring-white/10">
            {lock.encrypted ? (
              <Lock size={13} className={lock.weak ? 'text-amber-500' : 'text-emerald-600 dark:text-emerald-400'} aria-label={lockedLabel} />
            ) : (
              <LockOpen size={13} className="text-gray-400" aria-label={unlockedLabel} />
            )}
          </span>
        )}
      </div>

      {/* Filename / Inline rename */}
      {isRenaming ? (
        <input
          ref={renameRef}
          autoFocus
          type="text"
          value={inlineRename?.name ?? ''}
          onChange={(e) => onInlineRenameChange(e.target.value)}
          onKeyDown={handleRenameKeyDown}
          onBlur={onInlineRenameCommit}
          onClick={(e) => e.stopPropagation()}
          className="mt-1.5 px-1 w-full text-sm text-center bg-white dark:bg-gray-900 border border-blue-500 rounded outline-none"
        />
      ) : animateName ? (
        <DecryptingText
          text={!file.is_dir && !showFileExtensions && file.name.lastIndexOf('.') > 0
            ? file.name.substring(0, file.name.lastIndexOf('.'))
            : file.name}
          active={decrypting}
          delayMs={Math.min(cardIndex, 24) * 28}
          className="text-sm text-center leading-tight mt-1.5 max-w-full"
        />
      ) : (
        <span className="text-sm text-center leading-tight mt-1.5 line-clamp-2 max-w-full break-all">
          {!file.is_dir && !showFileExtensions && file.name.lastIndexOf('.') > 0
            ? file.name.substring(0, file.name.lastIndexOf('.'))
            : file.name}
        </span>
      )}

      {/* File size (only for files, not directories) */}
      {!file.is_dir && file.size !== null && (
        <span className="text-[10px] text-gray-500 mt-0.5">
          {formatBytes(file.size)}
        </span>
      )}

      {sameNameLeak && (
        <span
          className="inline-flex items-center px-1.5 py-0 mt-0.5 text-[9px] rounded-full bg-amber-100 text-amber-700 dark:bg-amber-900/40 dark:text-amber-300 leading-tight"
          title={sameNameLeakTooltip}
        >
          {sameNameLeakLabel}
        </span>
      )}
    </div>
  );
});

LargeIconCard.displayName = 'LargeIconCard';

// --- Main grid component ---

export function LargeIconsGrid({
  files,
  selectedFiles,
  currentPath,
  panelKey,
  isRemote,
  thumbnailScope,
  onFileClick,
  onFileDoubleClick,
  onNavigateUp,
  isAtRoot,
  getFileIcon,
  getFolderUpIcon,
  onContextMenu,
  onDragStart,
  onDragOver,
  onDrop,
  onDragLeave,
  onDragEnd,
  dragOverTarget,
  inlineRename,
  onInlineRenameChange,
  onInlineRenameCommit,
  onInlineRenameCancel,
  formatBytes,
  showFileExtensions = true,
  decrypting = false,
  archiveLockOf,
  lockedLabel,
  unlockedLabel,
  sameNameLeakOf,
  sameNameLeakLabel,
  sameNameLeakTooltip,
}: LargeIconsGridProps) {
  const t = useTranslation();
  const handleNavigateUp = useCallback(() => {
    if (!isAtRoot) onNavigateUp();
  }, [isAtRoot, onNavigateUp]);

  const shouldVirtualize = files.length > VIRTUALIZE_THRESHOLD;
  const hasNameBadge = Boolean(sameNameLeakOf);
  const virtualHeight = useMemo(() => shouldVirtualize
    ? cardHeight(files.some(file => !file.is_dir && IMAGE_EXTENSIONS.test(file.name)), hasNameBadge)
    : undefined, [files, shouldVirtualize, hasNameBadge]);

  const GoUpItem = (
    <div
      className={`flex flex-col items-center p-3 rounded-lg cursor-pointer transition-colors select-none ${
        isAtRoot ? 'opacity-50 cursor-not-allowed' : 'hover:bg-gray-700/30'
      }`}
      onClick={handleNavigateUp}
      title={t('browser.goUp')}
    >
      <div className="flex items-center justify-center w-16 h-16">
        {getFolderUpIcon ? getFolderUpIcon().icon : getFileIcon('..', true).icon}
      </div>
      <span className="text-sm text-center leading-tight mt-1.5 italic text-gray-500">..</span>
    </div>
  );

  const renderCard = useCallback((index: number) => {
    const file = files[index];
    return (
      <LargeIconCard
        key={`${file.name}-${index}`}
        file={file}
        isSelected={selectedFiles.has(file.name)}
        isDragOver={dragOverTarget === file.path}
        currentPath={currentPath}
        panelKey={panelKey}
        isRemote={isRemote}
        thumbnailScope={thumbnailScope}
        getFileIcon={getFileIcon}
        onFileClick={onFileClick}
        onFileDoubleClick={onFileDoubleClick}
        onContextMenu={onContextMenu}
        onDragStart={onDragStart}
        onDragOver={onDragOver}
        onDrop={onDrop}
        onDragLeave={onDragLeave}
        onDragEnd={onDragEnd}
        inlineRename={inlineRename}
        onInlineRenameChange={onInlineRenameChange}
        onInlineRenameCommit={onInlineRenameCommit}
        onInlineRenameCancel={onInlineRenameCancel}
        formatBytes={formatBytes}
        showFileExtensions={showFileExtensions}
        decrypting={decrypting}
        cardIndex={index}
        lock={archiveLockOf ? archiveLockOf(file) : null}
        lockedLabel={lockedLabel}
        unlockedLabel={unlockedLabel}
        sameNameLeak={sameNameLeakOf ? sameNameLeakOf(file) : false}
        sameNameLeakLabel={sameNameLeakLabel}
        sameNameLeakTooltip={sameNameLeakTooltip}
        height={virtualHeight}
      />
    );
  }, [files, selectedFiles, dragOverTarget, currentPath, panelKey, isRemote, thumbnailScope, getFileIcon, onFileClick,
    onFileDoubleClick, onContextMenu, onDragStart, onDragOver, onDrop, onDragLeave,
    onDragEnd, inlineRename, onInlineRenameChange, onInlineRenameCommit,
    onInlineRenameCancel, formatBytes, showFileExtensions, decrypting,
    archiveLockOf, lockedLabel, unlockedLabel,
    sameNameLeakOf, sameNameLeakLabel, sameNameLeakTooltip, virtualHeight]);

  // Non-virtualized path for small directories (<=100 items)
  if (!shouldVirtualize) {
    return (
      <div className="grid grid-cols-[repeat(auto-fill,minmax(120px,1fr))] gap-2 p-2">
        {GoUpItem}
        {files.map((_file, i) => renderCard(i))}
      </div>
    );
  }

  // Virtualized path for large directories (>100 items)
  return (
    <VirtuosoGrid
      totalCount={files.length}
      overscan={200}
      listClassName="grid grid-cols-[repeat(auto-fill,minmax(120px,1fr))] gap-2 p-2"
      components={{
        Header: () => <>{GoUpItem}</>,
      }}
      itemContent={renderCard}
      style={{ height: '100%' }}
    />
  );
}

export default LargeIconsGrid;
