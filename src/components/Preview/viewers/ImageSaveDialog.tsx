// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * ImageSaveDialog: AeroImage "Save As" modal
 *
 * Allows the user to choose filename, format, and quality before
 * saving a processed image via the Rust `process_image` command.
 */

import React, { useState, useMemo, useCallback, useEffect } from 'react';
import { X, Loader2 } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import {
    EditState,
    ImageResult,
    ImageSource,
    OUTPUT_FORMATS,
    WEBP_LOSSY_MAX_SIDE,
    buildOperations,
    canonicalImageFormat,
    isLossyReencode,
    formatLossKind,
} from '../types';
import { useI18n } from '../../../i18n';
import { useDraggableModal } from '../../../hooks/useDraggableModal';
import { useGuardedClose } from '../../../hooks/useGuardedClose';
import { GuardedCloseConfirm } from '../../GuardedCloseConfirm';

export interface ImageSaveDialogProps {
    isOpen: boolean;
    filePath: string;
    fileName: string;
    editState: EditState;
    originalDimensions: { width: number; height: number };
    onSaved: (result: ImageResult) => void;
    onClose: () => void;
}

function computeOutputDimensions(
    original: { width: number; height: number },
    state: EditState,
): { width: number; height: number } {
    let w = state.crop ? state.crop.width : original.width;
    let h = state.crop ? state.crop.height : original.height;
    if (state.resize) { w = state.resize.width; h = state.resize.height; }
    if (state.rotation === 90 || state.rotation === 270) { [w, h] = [h, w]; }
    return { width: Math.round(w), height: Math.round(h) };
}

/**
 * Where "Save Copy" writes: the typed name reduced to its last component, in
 * the image's own folder. A name holding `/`, `\\` or `..` used to be joined
 * as typed and the copy landed outside the folder (deep-scan 81); an empty,
 * `.` or `..` name falls back to the original's base name. The copy never takes
 * the path of `original`, in whatever letter case or Unicode form: some disks
 * read those as one file, and only Replace may write it.
 */
export function copyOutputPath(directory: string, name: string, baseName: string, format: string, original?: string): string {
    const last = (name.split(/[\\/]/).pop() ?? '').trim();
    const fallback = baseName.split(/[\\/]/).pop() ?? '';
    const plain = last === '' || last === '.' || last === '..' ? fallback : last;
    const copy = (stem: string) => `${directory}/${stem}_edited.${format}`;
    const sameFile = (path: string) => path.normalize('NFC').toLowerCase() === original?.normalize('NFC').toLowerCase();
    return sameFile(copy(plain)) ? copy(`${plain}_edited`) : copy(plain);
}

/**
 * What the filename field keeps of what is typed or pasted: no `/` or `\\`,
 * so the name shown is the name the copy gets, never a folder path that
 * `copyOutputPath` would silently reduce.
 */
export function copyNameInput(value: string): string {
    return value.replace(/[\\/]/g, '');
}

export const ImageSaveDialog: React.FC<ImageSaveDialogProps> = ({
    isOpen, filePath, fileName, editState, originalDimensions, onSaved, onClose,
}) => {
    const { t } = useI18n();
    const modalDrag = useDraggableModal();

    // Derive directory and base name from the original file path
    const directory = filePath.substring(0, filePath.lastIndexOf('/'));
    const baseName = fileName.replace(/\.[^.]+$/, '');
    const originalExt = (fileName.split('.').pop() ?? 'png').toLowerCase();
    const defaultFormat = OUTPUT_FORMATS.find(f => f.value === canonicalImageFormat(originalExt))?.value
        ?? 'png';

    const [name, setName] = useState(baseName);
    const [format, setFormat] = useState<string>(defaultFormat);
    const [quality, setQuality] = useState(90);
    const [webpQuality, setWebpQuality] = useState(80);
    const [webpLossless, setWebpLossless] = useState(true);
    const [source, setSource] = useState<ImageSource | null>(null);
    const [probeError, setProbeError] = useState<string | null>(null);
    const [saving, setSaving] = useState<'copy' | 'replace' | null>(null);
    const [error, setError] = useState<string | null>(null);
    const [ackReencode, setAckReencode] = useState(false);
    const [ackOneFrame, setAckOneFrame] = useState(false);

    // Reset state and probe the real source encoding on each open. A cleanup
    // flag drops late replies from a closed dialog or a superseded file.
    // `saving` stays: a save goes on after a close, and a second Replace beside
    // it would apply the same edits to a file that already has them.
    useEffect(() => {
        if (!isOpen) return;
        let active = true;
        setName(baseName);
        setFormat(defaultFormat);
        setQuality(90);
        setWebpQuality(80);
        setWebpLossless(true);
        setSource(null);
        setProbeError(null);
        setError(null);
        setAckReencode(false);
        setAckOneFrame(false);

        Promise.resolve()
            .then(() => invoke<ImageSource>('image_source_format', { inputPath: filePath }))
            .then(result => {
                if (!active) return;
                setSource(result);
                // The still of a lossy animation stays lossless by default:
                // no second generation of loss on top of the lost frames.
                setWebpLossless(result.format !== 'webp-lossy' || result.multiFrame);
            })
            .catch(err => {
                if (!active) return;
                setProbeError(String(err));
            });

        return () => { active = false; };
    }, [isOpen, filePath, baseName, defaultFormat]);

    // A change of target format or WebP lossy mode invalidates any prior
    // acknowledgement.
    useEffect(() => {
        setAckReencode(false);
    }, [format, webpLossless]);

    // A save in flight writes the file after a close: the backdrop is inert
    // while it runs, and the X and ESC ask first (Discussion #1527).
    // ESC goes through the hook too, which holds the key for the topmost
    // modal: the preview underneath leaves it alone while this is open.
    const guarded = useGuardedClose({ guard: saving !== null ? 'busy' : null, onClose, escape: isOpen });

    const outputDims = useMemo(
        () => computeOutputDimensions(originalDimensions, editState),
        [originalDimensions, editState],
    );

    const isWebpOutput = format === 'webp';
    const lossyWebpOutput = isWebpOutput && !webpLossless;
    const losslessOutput = formatLossKind(format, webpLossless) === 'lossless';
    const probeReady = source !== null && probeError === null;
    const lossyReencode = probeReady && isLossyReencode(source.format, format, webpLossless);
    const webpLimitExceeded = lossyWebpOutput
        && (outputDims.width > WEBP_LOSSY_MAX_SIDE || outputDims.height > WEBP_LOSSY_MAX_SIDE);
    // Replace overwrites the original path and therefore its extension; only
    // a matching (or canonical alias) format may write back into it.
    const replaceFormatMismatch = canonicalImageFormat(format) !== canonicalImageFormat(originalExt);
    const saveBlocked = saving !== null || !probeReady || webpLimitExceeded
        || (lossyReencode && !ackReencode);
    const copyBlocked = saveBlocked || !name.trim();
    // A save writes one still picture. A copy leaves the animation, or the other
    // pages, where they are; Replace loses them for good, so it asks first.
    const oneFrameOnly = probeReady && source.multiFrame;
    const replaceBlocked = saveBlocked || replaceFormatMismatch || (oneFrameOnly && !ackOneFrame);

    const sliderQuality = lossyWebpOutput ? webpQuality : quality;
    const save = useCallback(async (mode: 'copy' | 'replace') => {
        if (mode === 'copy' ? copyBlocked : replaceBlocked) return;
        setSaving(mode);
        setError(null);
        const outputPath = mode === 'replace'
            ? filePath
            : copyOutputPath(directory, name, baseName, format, filePath);
        try {
            const result = await invoke<ImageResult>('process_image', {
                inputPath: filePath,
                outputPath,
                operations: buildOperations(editState),
                jpegQuality: format === 'jpg' ? quality : null,
                webpQuality: lossyWebpOutput ? webpQuality : null,
            });
            onSaved(result);
        } catch (err) {
            setError(String(err));
        } finally {
            setSaving(null);
        }
    }, [
        copyBlocked, replaceBlocked, filePath, directory, name, baseName, format,
        quality, lossyWebpOutput, webpQuality, editState, onSaved,
    ]);

    if (!isOpen) return null;

    const label = (key: string, fallback: string) =>
        t(`preview.image.edit.${key}` as never) || fallback;

    return (
        <div
            className="fixed inset-0 z-50 flex items-center justify-center bg-black/60"
            role="dialog"
            aria-modal="true"
            onClick={guarded.onBackdropClick}
        >
            <div
                {...modalDrag.panelProps}
                className="bg-[var(--color-bg-secondary)] rounded-lg shadow-2xl border border-[var(--color-border)] p-6 w-[420px] max-w-[90vw] max-h-[90vh] overflow-y-auto animate-scale-in"
            >
                {/* Header (drag handle) */}
                <div
                    {...modalDrag.dragHandleProps}
                    className="flex items-center justify-between mb-5 cursor-grab active:cursor-grabbing"
                >
                    <h2 className="text-lg font-semibold text-[var(--color-text-primary)]">
                        {label('saveTitle', 'Save Image')}
                    </h2>
                    <button onClick={guarded.requestClose} className="text-[var(--color-text-secondary)] hover:text-[var(--color-text-primary)] transition-colors">
                        <X size={18} />
                    </button>
                </div>

                {/* Filename */}
                <div className="flex items-center gap-2 mb-3">
                    <span className="text-sm text-[var(--color-text-secondary)] w-20 shrink-0">{label('saveFilename', 'Filename')}</span>
                    <input
                        className="flex-1 bg-[var(--color-bg-tertiary)] border border-[var(--color-border)] rounded-lg px-3 py-2 text-sm text-[var(--color-text-primary)] outline-none focus:border-[var(--color-accent)]"
                        value={name}
                        onChange={e => setName(copyNameInput(e.target.value))}
                    />
                    <span className="text-sm text-[var(--color-text-secondary)]">.{format}</span>
                </div>

                {/* Format */}
                <div className="flex items-center gap-2 mb-3">
                    <span className="text-sm text-[var(--color-text-secondary)] w-20 shrink-0">{label('saveFormat', 'Format')}</span>
                    <select
                        className="flex-1 bg-[var(--color-bg-tertiary)] border border-[var(--color-border)] rounded-lg px-3 py-2 text-sm text-[var(--color-text-primary)] outline-none focus:border-[var(--color-accent)]"
                        value={format}
                        onChange={e => setFormat(e.target.value)}
                    >
                        {OUTPUT_FORMATS.map(f => (
                            <option key={f.value} value={f.value}>{f.label}</option>
                        ))}
                    </select>
                </div>

                {/* Lossless / lossy nature of the chosen output format (#270) */}
                <div
                    className={`flex items-start gap-2 mb-3 rounded-lg border px-3 py-2 ${
                        losslessOutput
                            ? 'border-green-500/30 bg-green-500/10'
                            : 'border-amber-500/30 bg-amber-500/10'
                    }`}
                >
                    <span
                        data-testid="format-loss-badge"
                        className={`shrink-0 px-1.5 py-px rounded text-[9px] font-semibold uppercase tracking-wide border ${
                            losslessOutput
                                ? 'bg-green-500/15 text-green-300 border-green-500/40'
                                : 'bg-amber-500/15 text-amber-300 border-amber-500/40'
                        }`}
                    >
                        {losslessOutput ? label('lossless', 'Lossless') : label('lossy', 'Lossy')}
                    </span>
                    <p className="text-xs text-[var(--color-text-secondary)] leading-snug">
                        {losslessOutput
                            ? label('formatLosslessNote', 'Lossless format: pixels are stored exactly. Lossy edits above still change the image.')
                            : label('formatLossyNote', 'Lossy format: re-encoding discards some image data, including any lossless edits.')}
                    </p>
                </div>

                {/* Lossy -> lossy re-encode: require an explicit acknowledgement */}
                {lossyReencode && (
                    <div
                        data-testid="reencode-warning"
                        className="flex flex-col gap-2 mb-3 rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2"
                    >
                        <p className="text-xs text-amber-300 font-semibold leading-snug">
                            {label('reencodeWarnTitle', 'Lossy to lossy conversion')}
                        </p>
                        <p className="text-xs text-[var(--color-text-secondary)] leading-snug">
                            {label(
                                'reencodeWarnNote',
                                'Converting one lossy format to another re-encodes the image and adds a second, permanent generation of loss. Saving in a lossless format, such as PNG, avoids it.',
                            )}
                        </p>
                        <label className="flex items-start gap-2 cursor-pointer text-xs text-[var(--color-text-primary)]">
                            <input
                                type="checkbox"
                                data-testid="reencode-ack"
                                checked={ackReencode}
                                onChange={e => setAckReencode(e.target.checked)}
                                className="mt-0.5 accent-amber-500"
                            />
                            <span>{label('reencodeAck', 'I understand and want to re-encode anyway')}</span>
                        </label>
                    </div>
                )}

                {/* Other frames or pages are not in the saved file */}
                {oneFrameOnly && (
                    <div
                        data-testid="one-frame-warning"
                        className="flex flex-col gap-2 mb-3 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2"
                    >
                        <p className="text-xs text-[var(--color-text-secondary)] leading-snug">
                            {label(
                                'oneFrameNote',
                                'This file has several frames or pages. Only the first one is saved.',
                            )}
                        </p>
                        {!replaceFormatMismatch && (
                            <label className="flex items-start gap-2 cursor-pointer text-xs text-[var(--color-text-primary)]">
                                <input
                                    type="checkbox"
                                    data-testid="one-frame-ack"
                                    checked={ackOneFrame}
                                    onChange={e => setAckOneFrame(e.target.checked)}
                                    className="mt-0.5 accent-red-500"
                                />
                                <span>{label('oneFrameAck', 'Replace the original anyway and lose the other frames or pages')}</span>
                            </label>
                        )}
                    </div>
                )}

                {/* WebP Lossless switch */}
                {isWebpOutput && (
                    <div className="flex items-center mb-3">
                        <label className="flex items-center gap-2 cursor-pointer text-sm text-[var(--color-text-primary)]">
                            <input
                                type="checkbox"
                                role="switch"
                                data-testid="webp-lossless-toggle"
                                checked={webpLossless}
                                disabled={!probeReady || saving !== null}
                                onChange={e => setWebpLossless(e.target.checked)}
                                className="accent-blue-500"
                            />
                            <span>{label('lossless', 'Lossless')}</span>
                        </label>
                    </div>
                )}

                {/* Quality (JPEG or lossy WebP, independent defaults) */}
                {(format === 'jpg' || lossyWebpOutput) && (
                    <div className="flex items-center gap-2 mb-3">
                        <span className="text-sm text-[var(--color-text-secondary)] w-20 shrink-0">{label('saveQuality', 'Quality')}</span>
                        <input
                            type="range" min={1} max={100} value={sliderQuality}
                            aria-label={label('saveQuality', 'Quality')}
                            data-testid={lossyWebpOutput ? 'webp-quality-slider' : 'jpeg-quality-slider'}
                            onChange={e => (lossyWebpOutput ? setWebpQuality : setQuality)(Number(e.target.value))}
                            className="flex-1 accent-blue-500"
                        />
                        <span className="text-sm text-[var(--color-text-primary)] w-8 text-right">{sliderQuality}</span>
                    </div>
                )}

                {/* Lossy WebP dimension ceiling */}
                {webpLimitExceeded && (
                    <p data-testid="webp-limit-warning" className="text-xs text-amber-400 mb-3 leading-snug">
                        {label('webpLimit', 'Lossy WebP supports up to 16,383 pixels per side. Choose Lossless or resize the image.')}
                    </p>
                )}

                {/* Output dimensions */}
                <p className="text-sm text-[var(--color-text-secondary)] mb-5">
                    {label('saveDimensions', 'Output')}: {outputDims.width} &times; {outputDims.height} px
                </p>

                {/* Action buttons */}
                <div className="flex gap-3 mb-2">
                    <button
                        onClick={() => save('copy')}
                        disabled={copyBlocked}
                        data-testid="save-copy-button"
                        className="flex-1 flex items-center justify-center gap-2 bg-[var(--color-accent)] hover:bg-[var(--color-accent-hover)] disabled:opacity-50 text-white px-4 py-2 rounded-lg text-sm font-medium transition-colors"
                    >
                        {saving === 'copy' && <Loader2 size={14} className="animate-spin" />}
                        {saving === 'copy' ? label('saveSaving', 'Saving...') : label('saveAsCopy', 'Save Copy')}
                    </button>
                    <button
                        onClick={() => save('replace')}
                        disabled={replaceBlocked}
                        data-testid="save-replace-button"
                        className="flex-1 flex items-center justify-center gap-2 bg-[var(--color-bg-tertiary)] hover:bg-[var(--color-surface-hover)] disabled:opacity-50 text-[var(--color-text-primary)] px-4 py-2 rounded-lg text-sm font-medium transition-colors"
                    >
                        {saving === 'replace' && <Loader2 size={14} className="animate-spin" />}
                        {saving === 'replace' ? label('saveSaving', 'Saving...') : label('saveReplace', 'Replace Original')}
                    </button>
                </div>

                {/* Replace warning */}
                <p data-testid="replace-note" className="text-xs text-amber-400 mb-1">
                    {replaceFormatMismatch
                        ? label('replaceFormatNote', 'The original can only be replaced in its own format. Save a copy to use this one.')
                        : label('saveReplaceConfirm', 'This will overwrite the original file')}
                </p>

                {/* Source probe or save error message */}
                {probeError && (
                    <p data-testid="source-probe-error" className="text-xs text-red-400 mt-2 break-words">{probeError}</p>
                )}
                {error && (
                    <p className="text-xs text-red-400 mt-2 break-words">{error}</p>
                )}
            </div>
            {guarded.confirmOpen && guarded.confirmKind && (
                <GuardedCloseConfirm
                    kind={guarded.confirmKind}
                    canAbort={guarded.canAbort}
                    onKeep={guarded.cancelConfirm}
                    onConfirm={guarded.confirmAndClose}
                />
            )}
        </div>
    );
};
