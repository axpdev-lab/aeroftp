// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useId } from 'react';

// SVG icons from simple-icons (https://github.com/simple-icons/simple-icons)
// Colors from official brand guidelines

interface IconProps {
    size?: number;
    className?: string;
}

// Generic regional cloud glyph for Amazon Bedrock; no AWS trademark artwork.
export const BedrockIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round">
        <path d="M5 16.5a4 4 0 0 1-.5-7.8A7.5 7.5 0 0 1 19 9a4 4 0 0 1 0 8H6" />
        <path d="m8 13 2.5 2.5L16 10" />
    </svg>
);

// Google Gemini - Official blue/gradient
export const GeminiIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg
        viewBox="0 0 24 24"
        width={size}
        height={size}
        className={className}
        fill="currentColor"
    >
        <path d="M11.04 19.32Q12 21.51 12 24q0-2.49.93-4.68.96-2.19 2.58-3.81t3.81-2.55Q21.51 12 24 12q-2.49 0-4.68-.93a12.3 12.3 0 0 1-3.81-2.58 12.3 12.3 0 0 1-2.58-3.81Q12 2.49 12 0q0 2.49-.96 4.68-.93 2.19-2.55 3.81a12.3 12.3 0 0 1-3.81 2.58Q2.49 12 0 12q2.49 0 4.68.96 2.19.93 3.81 2.55t2.55 3.81" />
    </svg>
);

// OpenAI - Official black/white (simplified logo)
export const OpenAIIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg
        viewBox="0 0 24 24"
        width={size}
        height={size}
        className={className}
        fill="currentColor"
    >
        <path d="M22.282 9.821a5.985 5.985 0 0 0-.516-4.91 6.046 6.046 0 0 0-6.51-2.9A6.065 6.065 0 0 0 4.981 4.18a5.985 5.985 0 0 0-3.998 2.9 6.046 6.046 0 0 0 .743 7.097 5.98 5.98 0 0 0 .51 4.911 6.051 6.051 0 0 0 6.515 2.9A5.985 5.985 0 0 0 13.26 24a6.056 6.056 0 0 0 5.772-4.206 5.99 5.99 0 0 0 3.997-2.9 6.056 6.056 0 0 0-.747-7.073zM13.26 22.43a4.476 4.476 0 0 1-2.876-1.04l.141-.081 4.779-2.758a.795.795 0 0 0 .392-.681v-6.737l2.02 1.168a.071.071 0 0 1 .038.052v5.583a4.504 4.504 0 0 1-4.494 4.494zM3.6 18.304a4.47 4.47 0 0 1-.535-3.014l.142.085 4.783 2.759a.771.771 0 0 0 .78 0l5.843-3.369v2.332a.08.08 0 0 1-.033.062L9.74 19.95a4.5 4.5 0 0 1-6.14-1.646zM2.34 7.896a4.485 4.485 0 0 1 2.366-1.973V11.6a.766.766 0 0 0 .388.677l5.815 3.355-2.02 1.168a.076.076 0 0 1-.071 0l-4.83-2.786A4.504 4.504 0 0 1 2.34 7.872zm16.597 3.855l-5.833-3.387L15.119 7.2a.076.076 0 0 1 .071 0l4.83 2.791a4.494 4.494 0 0 1-.676 8.105v-5.678a.79.79 0 0 0-.407-.667zm2.01-3.023l-.141-.085-4.774-2.782a.776.776 0 0 0-.785 0L9.409 9.23V6.897a.066.066 0 0 1 .028-.061l4.83-2.787a4.5 4.5 0 0 1 6.68 4.66zm-12.64 4.135l-2.02-1.164a.08.08 0 0 1-.038-.057V6.075a4.5 4.5 0 0 1 7.375-3.453l-.142.08-4.778 2.758a.795.795 0 0 0-.393.681zm1.097-2.365l2.602-1.5 2.607 1.5v2.999l-2.597 1.5-2.607-1.5z" />
    </svg>
);

// Anthropic Claude - Official A logo
export const AnthropicIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg
        viewBox="0 0 24 24"
        width={size}
        height={size}
        className={className}
        fill="currentColor"
    >
        <path d="M17.3041 3.541h-3.6718l6.696 16.918H24Zm-10.6082 0L0 20.459h3.7442l1.3693-3.5527h7.0052l1.3693 3.5528h3.7442L10.5363 3.5409Zm-.3712 10.2232 2.2914-5.9456 2.2914 5.9456Z" />
    </svg>
);

// xAI (Grok) - Official logo
export const XAIIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="currentColor" fillRule="evenodd">
        <path d="M6.469 8.776L16.512 23h-4.464L2.005 8.776H6.47zm-.004 7.9l2.233 3.164L6.467 23H2l4.465-6.324zM22 2.582V23h-3.659V7.764L22 2.582zM22 1l-9.952 14.095-2.233-3.163L17.533 1H22z" />
    </svg>
);

// OpenRouter - Official logo
export const OpenRouterIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="currentColor" fillRule="evenodd">
        <path d="M16.804 1.957l7.22 4.105v.087L16.73 10.21l.017-2.117-.821-.03c-1.059-.028-1.611.002-2.268.11-1.064.175-2.038.577-3.147 1.352L8.345 11.03c-.284.195-.495.336-.68.455l-.515.322-.397.234.385.23.53.338c.476.314 1.17.796 2.701 1.866 1.11.775 2.083 1.177 3.147 1.352l.3.045c.694.091 1.375.094 2.825.033l.022-2.159 7.22 4.105v.087L16.589 22l.014-1.862-.635.022c-1.386.042-2.137.002-3.138-.162-1.694-.28-3.26-.926-4.881-2.059l-2.158-1.5a21.997 21.997 0 00-.755-.498l-.467-.28a55.927 55.927 0 00-.76-.43C2.908 14.73.563 14.116 0 14.116V9.888l.14.004c.564-.007 2.91-.622 3.809-1.124l1.016-.58.438-.274c.428-.28 1.072-.726 2.686-1.853 1.621-1.133 3.186-1.78 4.881-2.059 1.152-.19 1.974-.213 3.814-.138l.02-1.907z" />
    </svg>
);

// Ollama - Official llama logo
export const OllamaIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="currentColor" fillRule="evenodd">
        <path d="M7.905 1.09c.216.085.411.225.588.41.295.306.544.744.734 1.263.191.522.315 1.1.362 1.68a5.054 5.054 0 012.049-.636l.051-.004c.87-.07 1.73.087 2.48.474.101.053.2.11.297.17.05-.569.172-1.134.36-1.644.19-.52.439-.957.733-1.264a1.67 1.67 0 01.589-.41c.257-.1.53-.118.796-.042.401.114.745.368 1.016.737.248.337.434.769.561 1.287.23.934.27 2.163.115 3.645l.053.04.026.019c.757.576 1.284 1.397 1.563 2.35.435 1.487.216 3.155-.534 4.088l-.018.021.002.003c.417.762.67 1.567.724 2.4l.002.03c.064 1.065-.2 2.137-.814 3.19l-.007.01.01.024c.472 1.157.62 2.322.438 3.486l-.006.039a.651.651 0 01-.747.536.648.648 0 01-.54-.742c.167-1.033.01-2.069-.48-3.123a.643.643 0 01.04-.617l.004-.006c.604-.924.854-1.83.8-2.72-.046-.779-.325-1.544-.8-2.273a.644.644 0 01.18-.886l.009-.006c.243-.159.467-.565.58-1.12a4.229 4.229 0 00-.095-1.974c-.205-.7-.58-1.284-1.105-1.683-.595-.454-1.383-.673-2.38-.61a.653.653 0 01-.632-.371c-.314-.665-.772-1.141-1.343-1.436a3.288 3.288 0 00-1.772-.332c-1.245.099-2.343.801-2.67 1.686a.652.652 0 01-.61.425c-1.067.002-1.893.252-2.497.703-.522.39-.878.935-1.066 1.588a4.07 4.07 0 00-.068 1.886c.112.558.331 1.02.582 1.269l.008.007c.212.207.257.53.109.785-.36.622-.629 1.549-.673 2.44-.05 1.018.186 1.902.719 2.536l.016.019a.643.643 0 01.095.69c-.576 1.236-.753 2.252-.562 3.052a.652.652 0 01-1.269.298c-.243-1.018-.078-2.184.473-3.498l.014-.035-.008-.012a4.339 4.339 0 01-.598-1.309l-.005-.019a5.764 5.764 0 01-.177-1.785c.044-.91.278-1.842.622-2.59l.012-.026-.002-.002c-.293-.418-.51-.953-.63-1.545l-.005-.024a5.352 5.352 0 01.093-2.49c.262-.915.777-1.701 1.536-2.269.06-.045.123-.09.186-.132-.159-1.493-.119-2.73.112-3.67.127-.518.314-.95.562-1.287.27-.368.614-.622 1.015-.737.266-.076.54-.059.797.042zm4.116 9.09c.936 0 1.8.313 2.446.855.63.527 1.005 1.235 1.005 1.94 0 .888-.406 1.58-1.133 2.022-.62.375-1.451.557-2.403.557-1.009 0-1.871-.259-2.493-.734-.617-.47-.963-1.13-.963-1.845 0-.707.398-1.417 1.056-1.946.668-.537 1.55-.849 2.485-.849zm0 .896a3.07 3.07 0 00-1.916.65c-.461.37-.722.835-.722 1.25 0 .428.21.829.61 1.134.455.347 1.124.548 1.943.548.799 0 1.473-.147 1.932-.426.463-.28.7-.686.7-1.257 0-.423-.246-.89-.683-1.256-.484-.405-1.14-.643-1.864-.643zm.662 1.21l.004.004c.12.151.095.37-.056.49l-.292.23v.446a.375.375 0 01-.376.373.375.375 0 01-.376-.373v-.46l-.271-.218a.347.347 0 01-.052-.49.353.353 0 01.494-.051l.215.172.22-.174a.353.353 0 01.49.051zm-5.04-1.919c.478 0 .867.39.867.871a.87.87 0 01-.868.871.87.87 0 01-.867-.87.87.87 0 01.867-.872zm8.706 0c.48 0 .868.39.868.871a.87.87 0 01-.868.871.87.87 0 01-.867-.87.87.87 0 01.867-.872zM7.44 2.3l-.003.002a.659.659 0 00-.285.238l-.005.006c-.138.189-.258.467-.348.832-.17.692-.216 1.631-.124 2.782.43-.128.899-.208 1.404-.237l.01-.001.019-.034c.046-.082.095-.161.148-.239.123-.771.022-1.692-.253-2.444-.134-.364-.297-.65-.453-.813a.628.628 0 00-.107-.09L7.44 2.3zm9.174.04l-.002.001a.628.628 0 00-.107.09c-.156.163-.32.45-.453.814-.29.794-.387 1.776-.23 2.572l.058.097.008.014h.03a5.184 5.184 0 011.466.212c.086-1.124.038-2.043-.128-2.722-.09-.365-.21-.643-.349-.832l-.004-.006a.659.659 0 00-.285-.239h-.004z" />
    </svg>
);

// Kimi (Moonshot AI) - Official logo (blue K on dark background)
export const KimiIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
        <path d="M21.846 0a1.923 1.923 0 110 3.846H20.15a.226.226 0 01-.227-.226V1.923C19.923.861 20.784 0 21.846 0z" fill="#1783FF" />
        <path d="M11.065 11.199l7.257-7.2c.137-.136.06-.41-.116-.41H14.3a.164.164 0 00-.117.051l-7.82 7.756c-.122.12-.302.013-.302-.179V3.82c0-.127-.083-.23-.185-.23H3.186c-.103 0-.186.103-.186.23V19.77c0 .128.083.23.186.23h2.69c.103 0 .186-.102.186-.23v-3.25c0-.069.025-.135.069-.178l2.424-2.406a.158.158 0 01.205-.023l6.484 4.772a7.677 7.677 0 003.453 1.283c.108.012.2-.095.2-.23v-3.06c0-.117-.07-.212-.164-.227a5.028 5.028 0 01-2.027-.807l-5.613-4.064c-.117-.078-.132-.279-.028-.381z" fill="currentColor" />
    </svg>
);

// Alibaba Cloud Model Studio (BaiLian), supplied by the project owner.
export const AlibabaModelStudioIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} aria-hidden="true">
        <path d="M6.336 8.919v6.162l5.335-3.083L6.337 8.92z" fill="#1C54E3"></path><path d="M21.394 5.288s-.006-.006-.01-.006L17.01 2.754 6.336 8.92l5.335 3.082 9.701-5.6.016-.01a.635.635 0 00.006-1.1v-.003z" fill="#AA9AFF"></path><path d="M21.71 12.465a.62.62 0 00-.316.085s-.006 0-.009.003l-4.375 2.528 5.05 2.915h.006a2.06 2.06 0 00.28-1.04v-3.855a.637.637 0 00-.636-.636z" fill="#00EAD1"></path><path d="M22.06 17.996l-5.05-2.915L6.34 21.242l4.27 2.465s.016.006.022.012a2.102 2.102 0 002.093 0c.006-.003.016-.006.022-.012l8.538-4.93c.003 0 .006-.003.01-.006.321-.183.589-.45.775-.772h-.006l-.004-.003z" fill="#00CEC9"></path><path d="M11.672 11.998l-5.336 3.083-1.444.832-3.605 2.083H1.28c.173.303.416.555.709.738l.078.044.016.01.02.012 4.232 2.442 10.671-6.161-5.335-3.082z" fill="#00EAD1"></path><path d="M12.74.29c-.1-.06-.208-.107-.315-.148-.02-.006-.038-.016-.057-.022a2.121 2.121 0 00-.7-.12c-.233 0-.457.038-.668.11l-.031.01a2.196 2.196 0 00-.372.17L2.068 5.222s-.003 0-.006.003c-.324.183-.592.451-.781.773h.006l5.049 2.918L17.01 2.758 12.74.29z" fill="#7347FF"></path><path d="M1.287 6.001H1.28A2.06 2.06 0 001 7.041v9.915c0 .378.1.735.28 1.043h.007l5.049-2.918V8.919l-5.05-2.918z" fill="#0423DA"></path>
    </svg>
);

// DeepSeek - Official logo (blue dolphin/whale)
export const DeepSeekIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
        <path d="M23.748 4.482c-.254-.124-.364.113-.512.234-.051.039-.094.09-.137.136-.372.397-.806.657-1.373.626-.829-.046-1.537.214-2.163.848-.133-.782-.575-1.248-1.247-1.548-.352-.156-.708-.311-.955-.65-.172-.241-.219-.51-.305-.774-.055-.16-.11-.323-.293-.35-.2-.031-.278.136-.356.276-.313.572-.434 1.202-.422 1.84.027 1.436.633 2.58 1.838 3.393.137.093.172.187.129.323-.082.28-.18.552-.266.833-.055.179-.137.217-.329.14a5.526 5.526 0 01-1.736-1.18c-.857-.828-1.631-1.742-2.597-2.458a11.365 11.365 0 00-.689-.471c-.985-.957.13-1.743.388-1.836.27-.098.093-.432-.779-.428-.872.004-1.67.295-2.687.684a3.055 3.055 0 01-.465.137 9.597 9.597 0 00-2.883-.102c-1.885.21-3.39 1.102-4.497 2.623C.082 8.606-.231 10.684.152 12.85c.403 2.284 1.569 4.175 3.36 5.653 1.858 1.533 3.997 2.284 6.438 2.14 1.482-.085 3.133-.284 4.994-1.86.47.234.962.327 1.78.397.63.059 1.236-.03 1.705-.128.735-.156.684-.837.419-.961-2.155-1.004-1.682-.595-2.113-.926 1.096-1.296 2.746-2.642 3.392-7.003.05-.347.007-.565 0-.845-.004-.17.035-.237.23-.256a4.173 4.173 0 001.545-.475c1.396-.763 1.96-2.015 2.093-3.517.02-.23-.004-.467-.247-.588zM11.581 18c-2.089-1.642-3.102-2.183-3.52-2.16-.392.024-.321.471-.235.763.09.288.207.486.371.739.114.167.192.416-.113.603-.673.416-1.842-.14-1.897-.167-1.361-.802-2.5-1.86-3.301-3.307-.774-1.393-1.224-2.887-1.298-4.482-.02-.386.093-.522.477-.592a4.696 4.696 0 011.529-.039c2.132.312 3.946 1.265 5.468 2.774.868.86 1.525 1.887 2.202 2.891.72 1.066 1.494 2.082 2.48 2.914.348.292.625.514.891.677-.802.09-2.14.11-3.054-.614zm1-6.44a.306.306 0 01.415-.287.302.302 0 01.2.288.306.306 0 01-.31.307.303.303 0 01-.304-.308zm3.11 1.596c-.2.081-.399.151-.59.16a1.245 1.245 0 01-.798-.254c-.274-.23-.47-.358-.552-.758a1.73 1.73 0 01.016-.588c.07-.327-.008-.537-.239-.727-.187-.156-.426-.199-.688-.199a.559.559 0 01-.254-.078c-.11-.054-.2-.19-.114-.358.028-.054.16-.186.192-.21.356-.202.767-.136 1.146.016.352.144.618.408 1.001.782.391.451.462.576.685.914.176.265.336.537.445.848.067.195-.019.354-.25.452z" fill="#4D6BFE" />
    </svg>
);

// Mistral AI - Official pixel logo (orange #FF7000)
export const MistralIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
        <rect x="0" y="0" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="9.75" y="0" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="19.5" y="0" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="0" y="4.875" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="4.875" y="4.875" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="9.75" y="4.875" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="19.5" y="4.875" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="0" y="9.75" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="9.75" y="9.75" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="14.625" y="9.75" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="19.5" y="9.75" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="0" y="14.625" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="4.875" y="14.625" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="9.75" y="14.625" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="19.5" y="14.625" width="4.5" height="4.5" fill="#FFB800" />
        <rect x="0" y="19.5" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="9.75" y="19.5" width="4.5" height="4.5" fill="#FF7000" />
        <rect x="19.5" y="19.5" width="4.5" height="4.5" fill="#FF7000" />
    </svg>
);

// Groq - Minimalist G logo (red #F55036)
export const GroqIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#F55036">
        <path d="M12 0C5.373 0 0 5.373 0 12s5.373 12 12 12 12-5.373 12-12S18.627 0 12 0zm4.243 16.607h-2.672v-3.399h-3.399V16.5H7.5V7.5h2.672v3.036h3.399V7.5h2.672v9.107z" />
    </svg>
);

// Perplexity - Official logo (teal #20808D)
export const PerplexityIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#20808D">
        <path d="M12.168.002L5.584 5.25V0H4.066v7.37L.672 4.538l-.672.86L3.792 8.28H0v1.512h4.066v4.77L0 18.328v1.818l4.066-3.63v7.486h1.518v-5.688l5.516 5.672h.168l5.576-5.736v5.752h1.518v-7.478l4.066 3.622v-1.818l-4.066-3.766v-4.77H22.5V8.28h-3.552l3.78-2.87-.672-.86-3.624 2.832V0h-1.518v5.25L12.168.002zm.084 2.946L16.914 7.2v5.814L12.21 17.82l-4.626-4.806V7.2l4.668-4.252zM5.584 9.792v3.462l-2.16-1.998v-.696l2.16-.768zm12.834 0l2.1.768v.696l-2.1 1.998V9.792z" />
    </svg>
);

// Cohere - Official logo (purple-coral gradient)
export const CohereIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => {
    const gradId = useId();
    return (
        <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
            <path d="M8.084 2.607c-1.87 0-4.762.614-4.762 5.224C3.322 12 5.148 14.2 9.44 14.2c2.064 0 3.844-.505 5.396-1.538a.498.498 0 01.576.016l4.14 3.06c.208.154.2.488-.016.624C17.308 18.318 14.028 21.6 7.984 21.6 2.924 21.6 0 17.728 0 12.568c0-6.612 4.448-10.16 8.636-10.16 4.496 0 7.412 2.4 7.412 4.8 0 3.028-3.364 5.4-7.964 5.4" fill={`url(#${gradId})`} />
            <defs>
                <linearGradient id={gradId} x1="0%" y1="0%" x2="100%" y2="100%">
                    <stop offset="0%" stopColor="#6E57E0" />
                    <stop offset="100%" stopColor="#D18EE2" />
                </linearGradient>
            </defs>
        </svg>
    );
};

// Together AI - Official logo (blue #1B65ED)
export const TogetherIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#1B65ED">
        <path d="M7 4.5a2.5 2.5 0 115 0 2.5 2.5 0 01-5 0zm5 6.5H7v9h2v-5h1v5h2V11zm-7-2a2 2 0 114 0 2 2 0 01-4 0zm-1 3H2v8h1.5v-4H5v4h1.5v-8H5zm12-1a2 2 0 114 0 2 2 0 01-4 0zm-1 3h-1.5v8H16v-4h1.5v4H19v-8h-1.5z" />
    </svg>
);

// AI21 Labs - Official logo (dark blue #6C3AFF)
export const AI21Icon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#6C3AFF">
        <path d="M3.5 18h2.3L8 11.2h.05L10.2 18h2.3L16 6h-2.5l-2.3 7.1h-.05L8.8 6H6.5L4.2 13.1h-.05L1.8 6H0zm14 0h2V9.3L22 6h-2.6l-1.9 2.5L15.6 6H13l2.5 3.3z" />
    </svg>
);

// Cerebras - Official logo (blue #0066FF)
export const CerebrasIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#0066FF">
        <path d="M4 4h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 10h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 16h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4z" />
    </svg>
);

// SambaNova - Official logo (green #00C853)
export const SambaNovaIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#00C853">
        <path d="M2 12c0 5.52 4.48 10 10 10s10-4.48 10-10S17.52 2 12 2 2 6.48 2 12zm4-2l3 3-3 3V10zm5-4l3 3-3 3V6zm5 4l3 3-3 3V10z" />
    </svg>
);

// Fireworks AI - Official logo (orange #FF6D00)
export const FireworksIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#FF6D00">
        <path d="M12 2L9.19 8.63 2 9.24l5.46 4.73L5.82 21 12 17.27 18.18 21l-1.64-7.03L22 9.24l-7.19-.61zM12 15.4l-3.76 2.27 1-4.28-3.32-2.88 4.38-.37L12 6.1l1.71 4.04 4.38.37-3.32 2.88 1 4.28z" />
    </svg>
);

// NVIDIA - Official eye logo (green #76B900)
export const NvidiaIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#76B900">
        <path d="M8.948 8.798v-1.43a6.7 6.7 0 0 1 .424-.018c3.922-.124 6.493 3.374 6.493 3.374s-2.774 3.851-5.75 3.851c-.398 0-.787-.064-1.158-.185v-4.346c1.523.184 1.83.857 2.744 2.385l2.035-1.716s-1.487-1.95-3.997-1.95a6 6 0 0 0-.79.053m0-4.725v2.138l.424-.027c5.45-.185 9.01 4.473 9.01 4.473s-4.085 4.967-8.332 4.967c-.37 0-.733-.035-1.094-.1v1.324c.308.04.617.061.927.062 3.955 0 6.817-2.023 9.588-4.412.459.37 2.341 1.265 2.728 1.66-2.636 2.209-8.777 3.987-12.255 3.987-.335 0-.657-.02-.974-.05v1.86h15.036V4.073zm0 10.31v1.127c-3.656-.652-4.671-4.461-4.671-4.461s1.755-1.945 4.671-2.257v1.236h-.006c-1.529-.185-2.727 1.247-2.727 1.247s.674 2.42 2.733 3.108m-6.742-3.49s2.164-3.197 6.742-3.548V6.17C3.873 6.578 0 10.882 0 10.882s2.193 6.343 8.948 6.981v-1.272c-4.957-.624-6.742-5.7-6.742-5.7z" />
    </svg>
);

// Z.AI (Zhipu) - Stylized Z monogram (indigo #6366F1)
export const ZaiIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => {
    const gradId = useId();
    return (
        <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
            <rect x="2" y="2" width="20" height="20" rx="4" fill={`url(#${gradId})`} />
            <path d="M7 7h10v1.8l-7 7H17V18H7v-1.8l7-7H7z" fill="#FFFFFF" />
            <defs>
                <linearGradient id={gradId} x1="0%" x2="100%" y1="0%" y2="100%">
                    <stop offset="0%" stopColor="#6366F1" />
                    <stop offset="100%" stopColor="#8B5CF6" />
                </linearGradient>
            </defs>
        </svg>
    );
};

// Hyperbolic - Stylized H with wave (magenta #EC4899)
export const HyperbolicIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#EC4899">
        <path d="M3 4h3v7h12V4h3v16h-3v-7H6v7H3z" />
        <path d="M2 22c2.5-2 3.5-2 6 0s3.5 2 6 0 3.5-2 6 0v-1.8c-2.5 2-3.5 2-6 0s-3.5-2-6 0-3.5 2-6 0z" opacity="0.55" />
    </svg>
);

// Novita AI - Lightning spark (cyan #06B6D4)
export const NovitaIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => {
    const gradId = useId();
    return (
        <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
            <path d="M13 2L3 14h7l-1 8 10-12h-7z" fill={`url(#${gradId})`} />
            <defs>
                <linearGradient id={gradId} x1="0%" x2="100%" y1="0%" y2="100%">
                    <stop offset="0%" stopColor="#06B6D4" />
                    <stop offset="100%" stopColor="#6366F1" />
                </linearGradient>
            </defs>
        </svg>
    );
};

// Yi (01.AI) - "01" monogram (orange #FF6B35)
export const YiIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className} fill="#FF6B35">
        <path d="M7.5 4a3.5 3.5 0 0 1 3.5 3.5v9a3.5 3.5 0 1 1-7 0v-9A3.5 3.5 0 0 1 7.5 4m0 2a1.5 1.5 0 0 0-1.5 1.5v9a1.5 1.5 0 1 0 3 0v-9A1.5 1.5 0 0 0 7.5 6M15 4h2.5v16H15v-13l-2 .9V5.7z" />
    </svg>
);

// Kilo (Kilo Gateway) - "K" monogram on a dark tile (amber #F5C518)
export const KiloIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <svg viewBox="0 0 24 24" width={size} height={size} className={className}>
        <rect x="2" y="2" width="20" height="20" rx="5" fill="#0B0B0B" />
        <path d="M7.5 6h2.6v4.9L14.6 6h3.2l-5.2 6.1L18.1 18h-3.3l-3.5-5.3-1.2 1.4V18H7.5z" fill="#F5C518" />
    </svg>
);

// Neon (Neon AI Gateway) - the same brand mark as the Neon storage preset
export const NeonIcon: React.FC<IconProps> = ({ size = 16, className = '' }) => (
    <img src="/icons/providers/neon.png" alt="" width={size} height={size} className={className} style={{ objectFit: 'contain' }} />
);
