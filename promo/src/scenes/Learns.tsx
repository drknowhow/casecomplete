import React from 'react';
import {AbsoluteFill, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {C, F, type Layout} from '../theme';
import {Arrow, Kicker} from '../components/brand';

export const LEARNS_DUR = 192;

const Chip: React.FC<{
  frame: number;
  at: number;
  tag: string;
  tagColor: string;
  tagBg: string;
  sub: string;
  width: number;
  children: React.ReactNode;
}> = ({frame, at, tag, tagColor, tagBg, sub, width, children}) => {
  const {fps} = useVideoConfig();
  const s = spring({frame: frame - at, fps, config: {damping: 15, mass: 0.6}});
  return (
    <div
      style={{
        width,
        boxSizing: 'border-box',
        background: C.tile,
        border: `2px solid ${C.hair}`,
        borderLeft: `6px solid ${tagColor}`,
        borderRadius: 22,
        padding: '24px 32px',
        opacity: s,
        transform: `translateX(${(1 - s) * -60}px)`,
      }}
    >
      <div style={{display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 24}}>
        <div style={{fontFamily: F.body, fontSize: 40, color: C.paper, display: 'flex', alignItems: 'center', gap: 16}}>
          {children}
        </div>
        <div
          style={{
            fontFamily: F.body,
            fontWeight: 600,
            fontSize: 21,
            letterSpacing: '0.14em',
            textTransform: 'uppercase',
            color: tagColor,
            background: tagBg,
            borderRadius: 999,
            padding: '8px 18px',
            whiteSpace: 'nowrap',
          }}
        >
          {tag}
        </div>
      </div>
      <div style={{fontFamily: F.body, fontSize: 24, color: C.dim, marginTop: 8}}>{sub}</div>
    </div>
  );
};

// Measured: about four of five words offered were right, in a test on text written by people.
const RIGHT = [true, true, true, true, false];

const Offered: React.FC<{frame: number; width: number}> = ({frame, width}) => {
  const {fps} = useVideoConfig();
  const gap = 20;
  const box = (width - gap * (RIGHT.length - 1)) / RIGHT.length;
  return (
    <div style={{display: 'flex', flexDirection: 'column', gap: 30}}>
      <div style={{display: 'flex', alignItems: 'baseline', justifyContent: 'space-between'}}>
        <div
          style={{
            fontFamily: F.body,
            fontWeight: 600,
            fontSize: 21,
            letterSpacing: '0.14em',
            textTransform: 'uppercase',
            color: C.ghost,
          }}
        >
          Words offered
        </div>
        <div style={{fontFamily: F.display, fontWeight: 600, fontSize: 76, lineHeight: 1.1, color: C.paper}}>4 of 5 right</div>
      </div>
      <div style={{display: 'flex', gap}}>
        {RIGHT.map((ok, i) => {
          const s = spring({frame: frame - 40 - i * 9, fps, config: {damping: 14, mass: 0.6}});
          return (
            <div
              key={i}
              style={{
                width: box,
                height: box,
                boxSizing: 'border-box',
                borderRadius: 24,
                background: ok ? 'rgba(46,139,87,0.2)' : 'rgba(247,247,245,0.05)',
                border: `3px solid ${ok ? C.greenText : C.hairStrong}`,
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'center',
                opacity: s,
                transform: `scale(${0.7 + 0.3 * s})`,
              }}
            >
              <svg width={box * 0.5} height={box * 0.5} viewBox="0 0 40 40">
                <path
                  d={ok ? 'M7 21 L16 30 L33 11' : 'M11 11 L29 29 M29 11 L11 29'}
                  fill="none"
                  stroke={ok ? C.greenText : C.ghost}
                  strokeWidth="5"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              </svg>
            </div>
          );
        })}
      </div>
      <div style={{fontFamily: F.body, fontSize: 28, lineHeight: 1.4, color: C.dim}}>
        It shows a word only when it is sure enough. Rounded, from a test on text written by people.
      </div>
    </div>
  );
};

export const Learns: React.FC<{layout: Layout}> = ({layout}) => {
  const frame = useCurrentFrame();
  const {fps} = useVideoConfig();
  const portrait = layout === 'portrait';
  const head = spring({frame, fps, config: {damping: 200}, durationInFrames: 18});
  const chartIn = spring({frame: frame - 24, fps, config: {damping: 200}, durationInFrames: 20});
  const chipW = portrait ? 960 : 860;
  const mono: React.CSSProperties = {fontFamily: F.mono, fontSize: 38};

  return (
    <AbsoluteFill style={{padding: portrait ? '110px 60px' : '70px 120px', justifyContent: 'center'}}>
      <Kicker text="Learns" color={C.greenText} />
      <div
        style={{
          fontFamily: F.display,
          fontWeight: 600,
          fontSize: portrait ? 92 : 84,
          lineHeight: 1.08,
          letterSpacing: '-0.03em',
          color: C.paper,
          marginTop: 22,
          opacity: head,
          transform: `translateY(${(1 - head) * 30}px)`,
        }}
      >
        It learns how you type.
      </div>
      <div
        style={{
          display: 'flex',
          flexDirection: portrait ? 'column' : 'row',
          gap: portrait ? 56 : 60,
          marginTop: portrait ? 56 : 60,
          alignItems: 'flex-start',
        }}
      >
        <div style={{display: 'flex', flexDirection: 'column', gap: 24}}>
          <Chip
            frame={frame}
            at={14}
            tag="learned"
            tagColor={C.greenText}
            tagBg="rgba(46,139,87,0.2)"
            sub="You retyped it, so now it fixes itself."
            width={chipW}
          >
            <span style={{...mono, color: C.ghost}}>dimitr</span>
            <Arrow size={44} color={C.greenText} />
            <span style={{...mono, color: C.paper, fontWeight: 600}}>Dimitri</span>
          </Chip>
          <Chip
            frame={frame}
            at={36}
            tag="added"
            tagColor="#6FA2EA"
            tagBg="rgba(58,123,213,0.2)"
            sub="You undid the fix twice, so it is a word now."
            width={chipW}
          >
            <span>
              <span style={{...mono, fontWeight: 600}}>&lsquo;yepgent&rsquo;</span> added to your words
            </span>
          </Chip>
          <Chip
            frame={frame}
            at={58}
            tag="undone"
            tagColor={C.orange}
            tagBg="rgba(240,163,94,0.18)"
            sub="A fix you keep undoing backs off."
            width={chipW}
          >
            <span>Rule demoted after 6 undos</span>
          </Chip>
        </div>
        <div
          style={{
            boxSizing: 'border-box',
            width: portrait ? 960 : 760,
            background: C.tile,
            border: `2px solid ${C.hair}`,
            borderRadius: 24,
            padding: '26px 34px 30px',
            opacity: chartIn,
            transform: `translateY(${(1 - chartIn) * 30}px)`,
          }}
        >
          <Offered frame={frame} width={portrait ? 888 : 688} />
        </div>
      </div>
    </AbsoluteFill>
  );
};
