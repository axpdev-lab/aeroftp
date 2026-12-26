// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { normalizeLocalPath, editorPathsMatch } from '../../utils/localPath';
import React, { useState, useEffect, useRef, useCallback, useMemo } from 'react';
import { Code, Terminal, MessageSquare, X, Maximize2, Minimize2, Columns3 } from 'lucide-react';
import { PreviewFile, PanelVisibility, panelsWithIncomingFile } from './types';
import { CodeEditor } from './CodeEditor';
import { SSHTerminal, SshConnectionInfo } from './SSHTerminal';
import { readTextFile } from '@tauri-apps/plugin-fs';
import { AIChat } from './AIChat';
import { COMMAND_NOT_SENT, sendTerminalCommand, type CommandFailure } from './terminalCommands';
import { useTranslation } from '../../i18n';
import { CyberShieldIcon } from '../icons/CyberShieldIcon';
import { CyberToolsPanel } from '../CyberToolsPanel';
import type { EffectiveTheme } from '../../hooks/useTheme';
import { usePointerDrag } from '../../hooks/usePointerDrag';
import { isSafeLocalOpenPath, shellQuoteLocalPath } from '../../utils/openWithDefault';
import { panelsWithAgentTool, toolsPanelCapacity, type RegisterToolsControl } from '../../gui/toolsWorkspace';
import type { GuiToolsProjection } from '../../gui/toolsSchema';
import { GuiError } from '../../gui/errors';
import { TID } from '../../utils/testIds';

interface DevToolsV2Props {
    isOpen: boolean;
    registerGuiTools?: RegisterToolsControl;
    onGuiToolsState?: (state: GuiToolsProjection) => void;
    previewFile: PreviewFile | null;
    localPath?: string;
    remotePath?: string;
    onClose: () => void;
    onSaveFile?: (content: string, file: PreviewFile) => Promise<void>;
    onClearFile?: () => void;
    /** Monaco editor theme */
    editorTheme?: 'vs' | 'vs-dark' | 'tokyo-night' | 'cyber' | 'truedark' | 'green' | 'ice' | 'redhorse';
    /** App-level theme for DevTools panel styling */
    appTheme?: EffectiveTheme;
    /** SSH connection info for remote shell (when connected to SFTP) */
    sshConnection?: SshConnectionInfo | null;
    /** Active protocol type for AI context */
    providerType?: string;
    /** Connection status for AI context */
    isConnected?: boolean;
    /** Selected files for AI context */
    selectedFiles?: string[];
    /** The account a session tab was opened under. */
    tabOwner?: (sessionId: string | null | undefined) => string | undefined;
    /** The account that opened the connection on screen. */
    connectionOwner?: string;
    /** Server hostname */
    serverHost?: string;
    /** Server port */
    serverPort?: number;
    /** Server username */
    serverUser?: string;
    /** Which file panel the user is currently focused on */
    activeFilePanel?: 'remote' | 'local';
    /** Whether the remote connection is via AeroCloud (vs manual server) */
    isCloudConnection?: boolean;
    /** Callback when maximize state changes */
    onMaximizeChange?: (maximized: boolean) => void;
    /** GUI controller request to open/close the AI Settings modal inside the agent chat. */
    aiSettingsOpenRequest?: boolean;
    /** Callback to refresh file panels after AI tool mutations */
    onFileMutation?: (target: 'remote' | 'local' | 'both') => void;
    /** SEC-P1-06: TOFU host key check before SSH shell open */
    onCheckHostKey?: (host: string, port: number) => Promise<boolean>;
    /** Report unsaved CodeEditor buffer state to the File > Quit guard (7AWzYY). */
    onDirtyChange?: (dirty: boolean) => void;
    /** Lock CodeEditor mutations while File > Quit is committing (review 6213152952). */
    editingLocked?: boolean;
    /** Live synchronous lock check paired with `editingLocked`. */
    isEditingLocked?: () => boolean;
    /** The app or the account is locked: AeroAgent ends the turn in progress. */
    appLocked?: boolean;
}

export const DevToolsV2: React.FC<DevToolsV2Props> = ({
    isOpen,
    registerGuiTools,
    onGuiToolsState,
    previewFile,
    localPath,
    remotePath,
    onClose,
    onSaveFile,
    onClearFile,
    editorTheme = 'tokyo-night',
    appTheme = 'dark',
    sshConnection,
    providerType,
    isConnected,
    selectedFiles,
    tabOwner,
    connectionOwner,
    serverHost,
    serverPort,
    serverUser,
    activeFilePanel,
    isCloudConnection,
    onMaximizeChange,
    aiSettingsOpenRequest,
    onFileMutation,
    onCheckHostKey,
    onDirtyChange,
    editingLocked = false,
    isEditingLocked,
    appLocked,
}) => {
    const t = useTranslation();
    const containerRef = useRef<HTMLDivElement>(null);
    const [containerWidth, setContainerWidth] = useState(window.innerWidth);
    const [isMaximized, setIsMaximized] = useState(false);
    const [height, setHeight] = useState(500);
    const [panelRatios, setPanelRatios] = useState<number[]>([]);
    const [editorFile, setEditorFile] = useState<PreviewFile | null>(previewFile);
    const [editorDropActive, setEditorDropActive] = useState(false);
    const [terminalDropActive, setTerminalDropActive] = useState(false);
    const [dropInfoToast, setDropInfoToast] = useState<{ message: string; refused: boolean } | null>(null);
    const dropInfoTimeoutRef = useRef<number | null>(null);
    // The editor's file while it is dragged. Kept here, as the drag itself can
    // only be believed about a path, and not about a Windows one.
    const editorDragPath = useRef<string | null>(null);

    const getPathFromDataTransfer = useCallback((dt: DataTransfer): string | null => {
        const single = dt.getData('application/x-aeroftp-local-path');
        if (single && single.startsWith('/')) return single;

        const many = dt.getData('application/x-aeroftp-local-paths');
        if (many) {
            try {
                const parsed = JSON.parse(many);
                if (Array.isArray(parsed) && typeof parsed[0] === 'string' && parsed[0].startsWith('/')) {
                    return parsed[0];
                }
            } catch {
                // Ignore invalid payloads from external drags.
            }
        }

        const plain = dt.getData('text/plain');
        return plain && plain.startsWith('/') ? plain : null;
    }, []);

    const buildScriptRunCommand = useCallback((path: string): string | null => {
        if (!isSafeLocalOpenPath(path)) return null;
        const lower = path.toLowerCase();
        const ext = lower.includes('.') ? lower.slice(lower.lastIndexOf('.')) : '';
        const quoted = shellQuoteLocalPath(path);

        if (ext === '.ps1') return `pwsh ${quoted}`;
        if (ext === '.sh') return `bash ${quoted}`;
        if (ext === '.py') return `python ${quoted}`;
        return null;
    }, []);

    const isSupportedScriptPath = useCallback((path: string): boolean => {
        const lower = path.toLowerCase();
        return lower.endsWith('.ps1') || lower.endsWith('.sh') || lower.endsWith('.py');
    }, []);

    const canDropInEditor = useCallback((dt: DataTransfer): boolean => {
        const path = getPathFromDataTransfer(dt);
        return !!path && isSupportedScriptPath(path);
    }, [getPathFromDataTransfer, isSupportedScriptPath]);

    const maybeClearDropTarget = useCallback(
        (e: React.DragEvent<HTMLElement>, clearFn: () => void) => {
            const relatedTarget = e.relatedTarget as Node | null;
            if (!relatedTarget || !e.currentTarget.contains(relatedTarget)) {
                clearFn();
            }
        },
        []
    );

    const handleEditorDrop = useCallback(async (e: React.DragEvent<HTMLElement>) => {
        e.preventDefault();
        setEditorDropActive(false);
        const path = getPathFromDataTransfer(e.dataTransfer);
        if (!path || !isSupportedScriptPath(path)) return;

        try {
            const content = await readTextFile(path);
            const normalized = normalizeLocalPath(path);
            const name = normalized.split('/').pop() || path;
            setEditorFile({
                name,
                path,
                content,
                mimeType: 'text/plain',
                size: content.length,
                isRemote: false,
            });
            setPanels(prev => ({ ...prev, editor: true }));
        } catch {
            // Ignore unreadable file drops; App-level notifications stay centralized.
        }
    }, [getPathFromDataTransfer, isSupportedScriptPath]);

    const handleEditorDragStart = useCallback((e: React.DragEvent<HTMLDivElement>) => {
        if (!editorFile || editorFile.isRemote) {
            e.preventDefault();
            return;
        }
        const command = buildScriptRunCommand(editorFile.path);
        if (!command) {
            e.preventDefault();
            return;
        }
        e.dataTransfer.effectAllowed = 'copy';
        e.dataTransfer.setData('text/plain', editorFile.path);
        editorDragPath.current = editorFile.path;
    }, [buildScriptRunCommand, editorFile]);

    const canDropInTerminal = useCallback((dt: DataTransfer): boolean => {
        const path = editorDragPath.current ?? getPathFromDataTransfer(dt);
        return !!(path && buildScriptRunCommand(path));
    }, [buildScriptRunCommand, getPathFromDataTransfer]);

    const showDropInfo = useCallback((message: string | null, forMs = 0, refused = false) => {
        if (dropInfoTimeoutRef.current) window.clearTimeout(dropInfoTimeoutRef.current);
        setDropInfoToast(message === null ? null : { message, refused });
        dropInfoTimeoutRef.current = message === null ? null : window.setTimeout(() => {
            setDropInfoToast(null);
            dropInfoTimeoutRef.current = null;
        }, forMs);
    }, []);

    const handleTerminalDrop = useCallback((e: React.DragEvent<HTMLElement>) => {
        e.preventDefault();
        setTerminalDropActive(false);

        // A drag gives a path and never a command: the command is built here,
        // from the path of a script and nothing else.
        const path = editorDragPath.current ?? getPathFromDataTransfer(e.dataTransfer);
        editorDragPath.current = null;
        const command = path ? buildScriptRunCommand(path) : null;
        if (!command) return;

        setPanels(prev => ({ ...prev, terminal: true }));
        // Before the command goes out: the terminal takes the message back when
        // it cannot insert it.
        showDropInfo(t('devtools.terminalPanel.commandInsertedReview'), 2200);
        // Every script that can be dropped here is a file of this machine.
        sendTerminalCommand({ command, insertOnly: true, local: true });
    }, [buildScriptRunCommand, getPathFromDataTransfer, showDropInfo, t]);

    useEffect(() => {
        const takeBack = (e: Event) => {
            const { shown, unconfirmed, lineNotEmpty } = (e as CustomEvent<CommandFailure>).detail;
            if (shown) showDropInfo(null);
            else if (lineNotEmpty) showDropInfo(t('devtools.terminalPanel.lineNotEmpty'), 15000, true);
            else showDropInfo(t(`devtools.terminalPanel.${unconfirmed ? 'commandUnconfirmed' : 'commandNotSent'}`), 6000, true);
        };
        window.addEventListener(COMMAND_NOT_SENT, takeBack);
        return () => window.removeEventListener(COMMAND_NOT_SENT, takeBack);
    }, [showDropInfo, t]);

    useEffect(() => {
        return () => {
            if (dropInfoTimeoutRef.current) {
                window.clearTimeout(dropInfoTimeoutRef.current);
            }
        };
    }, []);

    // Theme-aware classes based on appTheme
    const theme = useMemo(() => {
        switch (appTheme) {
            // 'ice' is a light (frost) theme with no `.dark` class, so it must use
            // the light palette instead of falling through to the dark default,
            // which left the whole AeroTools panel dark under Ice.
            case 'ice':
            case 'light': return {
                panel: 'bg-gray-50 text-gray-900',
                toolbar: 'bg-gray-100 border-gray-300',
                border: 'border-gray-300',
                resizeHandle: 'bg-gray-300 hover:bg-blue-500',
                resizeBar: 'bg-gray-400 group-hover:bg-white',
                buttonInactive: 'text-gray-500 hover:text-gray-900 hover:bg-gray-200',
                buttonHover: 'hover:bg-gray-200',
                text: 'text-gray-600',
                divider: 'bg-gray-300',
                panelHeader: 'bg-gray-100/50 border-gray-300',
            };
            case 'tokyo': return {
                panel: 'bg-[#1a1b26] text-[#c0caf5]',
                toolbar: 'bg-[#16161e] border-[#292e42]',
                border: 'border-[#292e42]',
                resizeHandle: 'bg-[#292e42] hover:bg-[#7aa2f7]',
                resizeBar: 'bg-[#414868] group-hover:bg-[#7aa2f7]',
                buttonInactive: 'text-[#565f89] hover:text-[#c0caf5] hover:bg-[#292e42]',
                buttonHover: 'hover:bg-[#292e42]',
                text: 'text-[#565f89]',
                divider: 'bg-[#292e42]',
                panelHeader: 'bg-[#16161e]/50 border-[#292e42]',
            };
            case 'cyber': return {
                panel: 'bg-[#0a0e17] text-emerald-100',
                toolbar: 'bg-[#0d1117] border-emerald-900/40',
                border: 'border-emerald-900/40',
                resizeHandle: 'bg-[#0d1117] hover:bg-emerald-500',
                resizeBar: 'bg-emerald-800/60 group-hover:bg-emerald-400',
                buttonInactive: 'text-gray-500 hover:text-emerald-300 hover:bg-emerald-500/10',
                buttonHover: 'hover:bg-emerald-500/10',
                text: 'text-emerald-600/80',
                divider: 'bg-emerald-900/40',
                panelHeader: 'bg-[#0d1117]/50 border-emerald-900/40',
            };
            case 'truedark': return {
                panel: 'bg-[#0d1117] text-[#e6edf3]',
                toolbar: 'bg-[#010409] border-[#30363d]',
                border: 'border-[#30363d]',
                resizeHandle: 'bg-[#161b22] hover:bg-[#58a6ff]',
                resizeBar: 'bg-[#30363d] group-hover:bg-[#79c0ff]',
                buttonInactive: 'text-[#8b949e] hover:text-[#e6edf3] hover:bg-[#161b22]',
                buttonHover: 'hover:bg-[#161b22]',
                text: 'text-[#8b949e]',
                divider: 'bg-[#30363d]',
                panelHeader: 'bg-[#010409]/50 border-[#30363d]',
            };
            case 'green': return {
                panel: 'bg-[#0f1f17] text-[#e8f5ec]',
                toolbar: 'bg-[#081410] border-green-900/40',
                border: 'border-green-900/40',
                resizeHandle: 'bg-[#18302a] hover:bg-green-500',
                resizeBar: 'bg-green-800/60 group-hover:bg-green-400',
                buttonInactive: 'text-[#6b8a78] hover:text-[#e8f5ec] hover:bg-green-500/10',
                buttonHover: 'hover:bg-green-500/10',
                text: 'text-[#6b8a78]',
                divider: 'bg-green-900/40',
                panelHeader: 'bg-[#081410]/50 border-green-900/40',
            };
            case 'redhorse': return {
                panel: 'bg-[#111111] text-white',
                toolbar: 'bg-[#0a0a0a] border-white/10',
                border: 'border-white/10',
                resizeHandle: 'bg-[#1a1a1a] hover:bg-[#E32636]',
                resizeBar: 'bg-white/10 group-hover:bg-[#FF2800]',
                buttonInactive: 'text-[#b08488] hover:text-white hover:bg-red-500/10',
                buttonHover: 'hover:bg-red-500/10',
                text: 'text-[#b08488]',
                divider: 'bg-white/10',
                panelHeader: 'bg-[#0a0a0a]/50 border-white/10',
            };
            default: return { // dark
                panel: 'bg-gray-900 text-gray-100',
                toolbar: 'bg-gray-800 border-gray-700',
                border: 'border-gray-700',
                resizeHandle: 'bg-gray-700 hover:bg-blue-500',
                resizeBar: 'bg-gray-500 group-hover:bg-blue-400',
                buttonInactive: 'text-gray-400 hover:text-white hover:bg-gray-700',
                buttonHover: 'hover:bg-gray-700',
                text: 'text-gray-400',
                divider: 'bg-gray-600',
                panelHeader: 'bg-gray-800/50 border-gray-700',
            };
        }
    }, [appTheme]);

    // The text of an editor lives in its column: with unsaved changes, a
    // column turned off is hidden and not removed.
    const [editorDirty, setEditorDirty] = useState(false);
    const handleEditorDirty = useCallback((dirty: boolean) => {
        setEditorDirty(dirty);
        onDirtyChange?.(dirty);
    }, [onDirtyChange]);

    // Panel visibility state
    const [panels, setPanels] = useState<PanelVisibility>({
        editor: true,
        terminal: false,
        chat: false,
        security: false,
    });

    // A file handed in from outside (double-click, "View source", the OS file
    // association) must also make the Editor column visible. Setting only
    // `editorFile` opened the tab behind a hidden panel, so with the Editor
    // toggled off the app looked like it had ignored the action entirely: the
    // file was there, one toggle away, with nothing on screen to say so
    // (Ehud, #347, repro of 2026-08-06). `handleEditorDrop` already made this
    // guarantee for its own path; every other caller now gets it too.
    useEffect(() => {
        setEditorFile(previewFile);
        setPanels(prev => panelsWithIncomingFile(prev, !!previewFile));
    }, [previewFile]);

    // Track container width for responsive layout
    useEffect(() => {
        const updateWidth = () => {
            if (containerRef.current) {
                setContainerWidth(containerRef.current.offsetWidth);
            } else {
                setContainerWidth(window.innerWidth);
            }
        };

        // Initial update
        updateWidth();

        // Listen to window resize
        window.addEventListener('resize', updateWidth);

        // Listen for menu-triggered panel toggles
        const handleMenuToggle = (e: Event) => {
            const panel = (e as CustomEvent).detail as string;
            if (panel === 'editor' || panel === 'terminal' || panel === 'agent') {
                const key = panel === 'agent' ? 'chat' : panel;
                setPanels(prev => ({ ...prev, [key]: !prev[key as keyof PanelVisibility] }));
            }
        };
        window.addEventListener('devtools-panel-toggle', handleMenuToggle);

        // Listen for ensure-visible panel events (sent together with a terminal command)
        const handlePanelEnsure = (e: Event) => {
            const panel = (e as CustomEvent).detail as string;
            if (panel === 'editor' || panel === 'terminal' || panel === 'agent') {
                const key = panel === 'agent' ? 'chat' : panel;
                setPanels(prev => ({ ...prev, [key]: true }));
            }
        };
        window.addEventListener('devtools-panel-ensure', handlePanelEnsure);

        // Listen for solo-panel events (View > Editor/Terminal/Agent menu)
        const handlePanelSolo = (e: Event) => {
            const panel = (e as CustomEvent).detail as string;
            if (panel === 'editor' || panel === 'terminal' || panel === 'agent') {
                const key = panel === 'agent' ? 'chat' : panel;
                setPanels({
                    editor: key === 'editor',
                    terminal: key === 'terminal',
                    chat: key === 'chat',
                    security: false,
                });
            }
        };
        window.addEventListener('devtools-panel-solo', handlePanelSolo);

        // Also use ResizeObserver for container-specific changes
        let observer: ResizeObserver | null = null;
        if (containerRef.current) {
            observer = new ResizeObserver(() => updateWidth());
            observer.observe(containerRef.current);
        }

        return () => {
            window.removeEventListener('resize', updateWidth);
            window.removeEventListener('devtools-panel-toggle', handleMenuToggle);
            window.removeEventListener('devtools-panel-ensure', handlePanelEnsure);
            window.removeEventListener('devtools-panel-solo', handlePanelSolo);
            observer?.disconnect();
        };
    }, [isOpen]);

    // Calculate visible columns based on width and panel state
    const getVisiblePanels = useCallback((): (keyof PanelVisibility)[] => {
        const activePanels: (keyof PanelVisibility)[] = [];

        // Priority order: editor > terminal > chat > security
        if (panels.editor) activePanels.push('editor');
        if (panels.terminal) activePanels.push('terminal');
        if (panels.chat) activePanels.push('chat');
        if (panels.security) activePanels.push('security');

        // Use actual width (fallback to window width if 0)
        const width = containerWidth || window.innerWidth;

        // Limit based on responsive breakpoints
        const maxPanels = toolsPanelCapacity(width);

        // Return priority-based visible panels
        return activePanels.slice(0, maxPanels);
    }, [panels, containerWidth]);

    const visiblePanels = getVisiblePanels();
    const visiblePanelsKey = visiblePanels.join(',');
    useEffect(() => registerGuiTools?.({
        ensure: tool => {
            const next = panelsWithAgentTool(panels, tool, containerWidth || window.innerWidth);
            setPanels(next);
        },
        close: () => {
            if (panels.security) throw new GuiError('blocked');
            onClose();
        },
    }), [registerGuiTools, panels, containerWidth, onClose]);
    useEffect(() => {
        onGuiToolsState?.({ open: isOpen, protected: panels.security,
            visible_panels: isOpen ? visiblePanels.map(panel => panel === 'chat' ? 'agent' : panel) : [] });
    }, [isOpen, panels.security, visiblePanelsKey, onGuiToolsState]);

    // Reset panel width ratios when visible panels change
    useEffect(() => {
        const count = visiblePanels.length;
        setPanelRatios(count > 0 ? Array(count).fill(1 / count) : []);
    }, [visiblePanelsKey]);

    // Get CSS width for a panel based on its ratio
    const getPanelWidth = (panel: keyof PanelVisibility): string => {
        const idx = visiblePanels.indexOf(panel);
        if (idx < 0) return '0%';
        const ratio = panelRatios.length === visiblePanels.length ? panelRatios[idx] : (1 / visiblePanels.length);
        return `${(ratio ?? (1 / visiblePanels.length)) * 100}%`;
    };

    // Check if a panel is not the last visible (for placing resize handle after it)
    const isNotLastVisible = (panel: keyof PanelVisibility): boolean => {
        const idx = visiblePanels.indexOf(panel);
        return idx >= 0 && idx < visiblePanels.length - 1;
    };

    // Vertical resize: usePointerDrag captures on the handle so unmount
    // mid-drag releases pointer events cleanly (no global document listener
    // to forget removing).
    const vDragRef = useRef<{ y: number; startHeight: number } | null>(null);
    const { onPointerDown: onVResizePointerDown } = usePointerDrag({
        onPointerMove: (e) => {
            const s = vDragRef.current;
            if (!s) return;
            const delta = s.y - e.clientY;
            const maxHeight = window.innerHeight - 120;
            setHeight(Math.min(maxHeight, Math.max(200, s.startHeight + delta)));
        },
        onPointerUp: () => { vDragRef.current = null; },
        onPointerCancel: () => { vDragRef.current = null; },
    });
    const handleMouseDown = useCallback((e: React.PointerEvent<HTMLDivElement>) => {
        e.preventDefault();
        vDragRef.current = { y: e.clientY, startHeight: height };
        onVResizePointerDown(e);
    }, [height, onVResizePointerDown]);

    // Horizontal panel resize: same pattern, plus explicit body style cleanup
    // on pointer up/cancel.
    const hDragRef = useRef<{ x: number; startRatios: number[]; handleIndex: number; containerW: number } | null>(null);
    const { onPointerDown: onHResizePointerDown } = usePointerDrag({
        onPointerMove: (e) => {
            const s = hDragRef.current;
            if (!s) return;
            const MIN_RATIO = 0.15;
            const deltaPct = (e.clientX - s.x) / s.containerW;
            let left = s.startRatios[s.handleIndex] + deltaPct;
            let right = s.startRatios[s.handleIndex + 1] - deltaPct;
            if (left < MIN_RATIO) { right += left - MIN_RATIO; left = MIN_RATIO; }
            if (right < MIN_RATIO) { left += right - MIN_RATIO; right = MIN_RATIO; }
            const newRatios = [...s.startRatios];
            newRatios[s.handleIndex] = left;
            newRatios[s.handleIndex + 1] = right;
            setPanelRatios(newRatios);
        },
        onPointerUp: () => {
            hDragRef.current = null;
            document.body.style.userSelect = '';
            document.body.style.cursor = '';
        },
        onPointerCancel: () => {
            hDragRef.current = null;
            document.body.style.userSelect = '';
            document.body.style.cursor = '';
        },
    });
    const handlePanelResize = useCallback((handleIndex: number) => (e: React.PointerEvent<HTMLDivElement>) => {
        e.preventDefault();
        hDragRef.current = {
            x: e.clientX,
            startRatios: [...panelRatios],
            handleIndex,
            containerW: containerRef.current?.offsetWidth || window.innerWidth,
        };
        document.body.style.userSelect = 'none';
        document.body.style.cursor = 'col-resize';
        onHResizePointerDown(e);
    }, [panelRatios, onHResizePointerDown]);

    const togglePanel = (panel: keyof PanelVisibility) => {
        setPanels(prev => ({ ...prev, [panel]: !prev[panel] }));
    };

    // Listen for file changes from AeroAgent tools to refresh editor
    useEffect(() => {
        const handleFileChanged = async (e: Event) => {
            const { path } = (e as CustomEvent).detail;
            if (!editorFile || !path) return;

            // Check if the changed file matches the currently open file
            if (editorPathsMatch(path, editorFile.path || '', !!editorFile.isRemote)) {
                // Re-read the file content
                try {
                    const content = await readTextFile(path);
                    window.dispatchEvent(new CustomEvent('editor-reload', { detail: { path, content } }));
                } catch {
                    // File might not be readable (e.g., binary)
                }
            }
        };

        window.addEventListener('file-changed', handleFileChanged);
        return () => window.removeEventListener('file-changed', handleFileChanged);
    }, [editorFile]);

    // Keep mounted after first open to preserve AIChat state (history, conversations).
    // State, not a ref: the render reads it, and an update during render is
    // React's own way to adjust state from props.
    const [hasBeenOpened, setHasBeenOpened] = useState(isOpen);
    if (isOpen && !hasBeenOpened) setHasBeenOpened(true);
    if (!hasBeenOpened) return null;

    // Max height: leave space for header (~56px) + statusbar (~32px)
    const maxHeight = 'calc(100vh - 88px)';

    return (
        <div
            ref={containerRef}
            data-testid={TID.toolsWorkspace}
            className={`${theme.panel} border-t ${theme.border} flex flex-col flex-shrink-0 ${!isOpen ? 'hidden' : ''}`}
            style={{
                height: isMaximized ? maxHeight : height,
                maxHeight: maxHeight
            }}
        >
            {/* Resize handle */}
            <div
                onPointerDown={handleMouseDown}
                className={`h-2 ${theme.resizeHandle} cursor-ns-resize transition-colors flex-shrink-0 flex items-center justify-center group`}
            >
                <div className={`w-10 h-0.5 rounded-full ${theme.resizeBar} transition-colors`} />
            </div>

            {/* Toolbar */}
            <div className={`flex items-center justify-between px-3 py-1.5 ${theme.toolbar} border-b flex-shrink-0`}>
                <div className="flex items-center gap-2">
                    <span className={`text-xs font-medium ${theme.text}`}>{t('devtools.title')}</span>
                    <div className={`w-px h-4 ${theme.divider}`} />

                    {/* Panel toggles */}
                    <div className="flex items-center gap-1">
                        <button
                            onClick={() => togglePanel('editor')}
                            onDragEnter={(e) => {
                                if (!canDropInEditor(e.dataTransfer)) return;
                                e.preventDefault();
                                setEditorDropActive(true);
                            }}
                            onDragOver={(e) => {
                                if (!canDropInEditor(e.dataTransfer)) return;
                                e.preventDefault();
                                e.dataTransfer.dropEffect = 'copy';
                                setEditorDropActive(true);
                            }}
                            onDragLeave={(e) => maybeClearDropTarget(e, () => setEditorDropActive(false))}
                            onDrop={handleEditorDrop}
                            className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${editorDropActive ? 'ring-2 ring-blue-300 ring-offset-1 ring-offset-transparent' : ''} ${panels.editor
                                ? 'bg-blue-600 text-white'
                                : theme.buttonInactive
                                }`}
                            title={t('devtools.toggleEditor')}
                        >
                            <Code size={12} />
                            {t('devtools.editor')}
                        </button>
                        <button
                            onClick={() => togglePanel('terminal')}
                            onDragEnter={(e) => {
                                if (!canDropInTerminal(e.dataTransfer)) return;
                                e.preventDefault();
                                setTerminalDropActive(true);
                            }}
                            onDragOver={(e) => {
                                if (!canDropInTerminal(e.dataTransfer)) return;
                                e.preventDefault();
                                e.dataTransfer.dropEffect = 'copy';
                                setTerminalDropActive(true);
                            }}
                            onDragLeave={(e) => maybeClearDropTarget(e, () => setTerminalDropActive(false))}
                            onDrop={handleTerminalDrop}
                            className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${terminalDropActive ? 'ring-2 ring-emerald-300 ring-offset-1 ring-offset-transparent' : ''} ${panels.terminal
                                ? 'bg-green-600 text-white'
                                : theme.buttonInactive
                                }`}
                            title={t('devtools.toggleTerminal')}
                        >
                            <Terminal size={12} />
                            {t('devtools.terminal')}
                        </button>
                        <button
                            onClick={() => togglePanel('chat')}
                            className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${panels.chat
                                ? 'bg-purple-600 text-white'
                                : theme.buttonInactive
                                }`}
                            title={t('devtools.toggleAgent')}
                        >
                            <MessageSquare size={12} />
                            {t('devtools.agent')}
                        </button>
                        {/* Security Tools sits with the other three launchers and
                            carries its full label (Ehud #347): icon-only next to
                            the Maximise/Close buttons read as a window control, so
                            the entry point was being missed. Like them it toggles
                            a column (#347): the floating window is only the
                            Cyber-theme titlebar easter egg. */}
                        <button
                            onClick={() => togglePanel('security')}
                            className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${panels.security
                                ? 'bg-cyan-600 text-white'
                                : theme.buttonInactive
                                }`}
                            title={t('cyberTools.title')}
                        >
                            <CyberShieldIcon size={12} />
                            {t('cyberTools.title')}
                        </button>
                    </div>
                </div>

                <div className="flex items-center gap-1">
                    <button
                        onClick={() => { const next = !isMaximized; setIsMaximized(next); onMaximizeChange?.(next); }}
                        className={`p-1 ${theme.buttonHover} rounded transition-colors`}
                        title={isMaximized ? t('devtools.restore') : t('devtools.maximize')}
                    >
                        {isMaximized ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
                    </button>
                    <button
                        onClick={onClose}
                        className={`p-1 ${theme.buttonHover} rounded transition-colors`}
                        title={t('devtools.closeDevTools')}
                    >
                        <X size={14} />
                    </button>
                </div>
            </div>

            {/* Resizable Column Content Area */}
            <div className="relative flex-1 flex overflow-hidden">
                {/* Under the bar of the terminal, and at the top, away from its prompt. */}
                {dropInfoToast && (
                    <div
                        role="status"
                        className={`absolute right-4 top-16 z-40 max-w-md rounded-md border px-3 py-1.5 text-xs shadow-lg ${dropInfoToast.refused
                            ? 'border-amber-300 bg-amber-50 text-amber-900 dark:border-amber-700 dark:bg-amber-950 dark:text-amber-100'
                            : 'border-emerald-300 bg-emerald-50 text-emerald-900 dark:border-emerald-700 dark:bg-emerald-950 dark:text-emerald-100'}`}
                    >
                        {dropInfoToast.message}
                    </div>
                )}
                {visiblePanels.length === 0 && (
                    <div className={`flex-1 flex items-center justify-center ${theme.text} text-sm`}>
                        <Columns3 size={24} className="mr-2 opacity-50" />
                        {t('devtools.noPanelsActive')}
                    </div>
                )}
                {(visiblePanels.length > 0 || editorDirty) && (
                    <>
                        {(visiblePanels.includes('editor') || editorDirty) && (
                            <div
                                data-testid={TID.toolsPanel} data-tool="editor"
                                className={`flex flex-col overflow-hidden ${visiblePanels.includes('editor') ? '' : 'hidden'}`}
                                style={{ width: getPanelWidth('editor') }}
                                onDragEnter={(e) => {
                                    if (!canDropInEditor(e.dataTransfer)) return;
                                    e.preventDefault();
                                    setEditorDropActive(true);
                                }}
                                onDragOver={(e) => {
                                    if (!canDropInEditor(e.dataTransfer)) return;
                                    e.preventDefault();
                                    e.dataTransfer.dropEffect = 'copy';
                                    setEditorDropActive(true);
                                }}
                                onDragLeave={(e) => maybeClearDropTarget(e, () => setEditorDropActive(false))}
                                onDrop={handleEditorDrop}
                            >
                                <div
                                    className={`px-2 py-1 ${theme.panelHeader} border-b flex items-center gap-2`}
                                    draggable={!!editorFile && !editorFile.isRemote && !!buildScriptRunCommand(editorFile.path)}
                                    onDragStart={handleEditorDragStart}
                                    onDragEnd={() => { editorDragPath.current = null; }}
                                    title={editorFile && !editorFile.isRemote && buildScriptRunCommand(editorFile.path)
                                        ? t('devtools.editorPanel.dragToTerminalRun')
                                        : undefined}
                                >
                                    <Code size={12} className="text-blue-400" />
                                    <span className={`text-xs ${theme.text}`}>
                                        {editorFile?.name || t('devtools.noFileOpen')}
                                    </span>
                                </div>
                                <div className="flex-1 overflow-hidden">
                                    <CodeEditor
                                        file={editorFile}
                                        onSave={async (content) => {
                                            if (onSaveFile && editorFile) {
                                                await onSaveFile(content, editorFile);
                                            }
                                        }}
                                        onClose={() => {
                                            setEditorFile(null);
                                            onClearFile?.();
                                        }}
                                        className="h-full"
                                        theme={editorTheme}
                                        onDirtyChange={handleEditorDirty}
                                        editingLocked={editingLocked}
                                        isEditingLocked={isEditingLocked}
                                        onAskAgent={(code, fileName) => {
                                            setPanels(prev => ({ ...prev, chat: true }));
                                            window.dispatchEvent(new CustomEvent('aeroagent-ask', { detail: { code, fileName } }));
                                        }}
                                    />
                                </div>
                            </div>
                        )}

                        {/* Resize handle after editor */}
                        {visiblePanels.includes('editor') && isNotLastVisible('editor') && (
                            <div
                                onPointerDown={handlePanelResize(visiblePanels.indexOf('editor'))}
                                className={`w-1 cursor-col-resize ${theme.resizeHandle} transition-colors flex-shrink-0 group flex items-center justify-center`}
                            >
                                <div className={`w-0.5 h-8 rounded-full ${theme.resizeBar} transition-opacity`} />
                            </div>
                        )}

                        {visiblePanels.includes('terminal') && (
                            <div
                                data-testid={TID.toolsPanel} data-tool="terminal"
                                className="flex flex-col overflow-hidden"
                                style={{ width: getPanelWidth('terminal') }}
                                onDragEnter={(e) => {
                                    if (!canDropInTerminal(e.dataTransfer)) return;
                                    e.preventDefault();
                                    setTerminalDropActive(true);
                                }}
                                onDragOver={(e) => {
                                    if (!canDropInTerminal(e.dataTransfer)) return;
                                    e.preventDefault();
                                    e.dataTransfer.dropEffect = 'copy';
                                    setTerminalDropActive(true);
                                }}
                                onDragLeave={(e) => maybeClearDropTarget(e, () => setTerminalDropActive(false))}
                                onDrop={handleTerminalDrop}
                            >
                                <div className={`px-2 py-1 ${theme.panelHeader} border-b flex items-center gap-2`}>
                                    <Terminal size={12} className="text-green-400" />
                                    <span className={`text-xs ${theme.text}`}>{t('devtools.terminal')}</span>
                                </div>
                                <div className="flex-1 overflow-hidden bg-gray-900">
                                    <SSHTerminal className="h-full" localPath={localPath} sshConnection={sshConnection} appTheme={appTheme} onCheckHostKey={onCheckHostKey} />
                                </div>
                            </div>
                        )}

                        {/* Resize handle after terminal */}
                        {visiblePanels.includes('terminal') && isNotLastVisible('terminal') && (
                            <div
                                onPointerDown={handlePanelResize(visiblePanels.indexOf('terminal'))}
                                className={`w-1 cursor-col-resize ${theme.resizeHandle} transition-colors flex-shrink-0 group flex items-center justify-center`}
                            >
                                <div className={`w-0.5 h-8 rounded-full ${theme.resizeBar} transition-opacity`} />
                            </div>
                        )}

                        {/* Chat panel: always mounted to preserve AIChat state */}
                        <div
                            data-testid={TID.toolsPanel} data-tool="agent"
                            className={`flex flex-col overflow-hidden ${visiblePanels.includes('chat') ? '' : 'hidden'}`}
                            style={{ width: visiblePanels.includes('chat') ? getPanelWidth('chat') : undefined }}
                        >
                            <div className={`px-2 py-1 ${theme.panelHeader} border-b flex items-center gap-2`}>
                                <MessageSquare size={12} className="text-purple-400" />
                                <span className={`text-xs ${theme.text}`}>{t('devtools.agent')}</span>
                            </div>
                            <div className="flex-1 overflow-hidden">
                                <AIChat className="h-full" remotePath={remotePath} localPath={localPath} appTheme={appTheme} providerType={providerType} isConnected={isConnected} connectionOwner={connectionOwner} selectedFiles={selectedFiles} serverHost={serverHost} serverPort={serverPort} serverUser={serverUser} activeFilePanel={activeFilePanel} isCloudConnection={isCloudConnection} onFileMutation={onFileMutation} editorFileName={editorFile?.name} editorFilePath={editorFile?.path} editorFileIsRemote={!!editorFile?.isRemote} editorFileOwner={editorFile?.isRemote ? tabOwner?.(editorFile.target?.sessionId) : undefined} aiSettingsOpenRequest={aiSettingsOpenRequest} appLocked={appLocked} />
                            </div>
                        </div>

                        {/* Resize handle after chat */}
                        {visiblePanels.includes('chat') && isNotLastVisible('chat') && (
                            <div
                                onPointerDown={handlePanelResize(visiblePanels.indexOf('chat'))}
                                className={`w-1 cursor-col-resize ${theme.resizeHandle} transition-colors flex-shrink-0 group flex items-center justify-center`}
                            >
                                <div className={`w-0.5 h-8 rounded-full ${theme.resizeBar} transition-opacity`} />
                            </div>
                        )}

                        {/* Security Tools: unmounted while AeroTools is closed (it only
                            hides itself), so its secrets and any staged copy of a
                            dropped file go away on close, as they did with the window */}
                        {isOpen && visiblePanels.includes('security') && (
                            <div
                                data-testid={TID.toolsPanel} data-tool="security" data-agent="deny"
                                className="flex flex-col overflow-hidden"
                                style={{ width: getPanelWidth('security') }}
                            >
                                <div className={`px-2 py-1 ${theme.panelHeader} border-b flex items-center gap-2`}>
                                    <CyberShieldIcon size={12} className="text-cyan-400" />
                                    <span className={`text-xs ${theme.text}`}>{t('cyberTools.title')}</span>
                                </div>
                                <CyberToolsPanel nativeDropScope="panel" />
                            </div>
                        )}
                    </>
                )}
            </div>
        </div >
    );
};

export default DevToolsV2;
