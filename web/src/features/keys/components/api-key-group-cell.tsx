/*
Copyright (C) 2023-2026 QuantumNous

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU Affero General Public License as
published by the Free Software Foundation, either version 3 of the
License, or (at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
GNU Affero General Public License for more details.

You should have received a copy of the GNU Affero General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>.

For commercial licensing, please contact support@quantumnous.com
*/
import { useTranslation } from 'react-i18next'

import { BadgeCell, TruncatedCell } from '@/components/data-table'
import { GroupBadge, GroupMultiplierBadge } from '@/components/group-badge'
import { StatusBadge } from '@/components/status-badge'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { useMediaQuery } from '@/hooks'
import { cn } from '@/lib/utils'

import { GroupRatioBadge, type GroupRatio } from './auto-group-visuals'

type ApiKeyGroupCellProps = {
  crossGroupRetry: boolean
  group: string
  ratio?: GroupRatio
  inheritedRatio?: number
  ratioLimitEnabled?: boolean
  maxGroupRatio?: number
  shouldReduceMotion: boolean
}

export function ApiKeyGroupCell(props: ApiKeyGroupCellProps) {
  const { t } = useTranslation()
  const isMobile = useMediaQuery('(max-width: 640px)')

  const group = props.group?.trim() || ''
  const limitEnabled = !!props.ratioLimitEnabled
  const maxRatio = Number((props.maxGroupRatio ?? 0).toFixed(6))

  if (group !== 'auto') {
    const ratio =
      group && typeof props.ratio === 'number' ? props.ratio : undefined
    const effectiveRatio = ratio ?? props.inheritedRatio
    const isExceeded =
      limitEnabled &&
      typeof effectiveRatio === 'number' &&
      effectiveRatio > maxRatio + 1e-9

    const baseGroupLabel = group || t('Follow user group')
    let tooltipContent = baseGroupLabel
    if (limitEnabled) {
      if (isExceeded) {
        tooltipContent = t(
          '{{group}} — Paused: group multiplier ({{ratio}}x) exceeds limit ({{max}}x)',
          {
            group: baseGroupLabel,
            ratio: effectiveRatio,
            max: maxRatio,
          }
        )
      } else {
        tooltipContent = t('{{group}} (multiplier limit: ≤{{max}}x)', {
          group: baseGroupLabel,
          max: maxRatio,
        })
      }
    }

    let widthClassName = 'max-w-50'
    if (isMobile) {
      widthClassName = 'w-full'
    } else if (limitEnabled) {
      widthClassName = 'max-w-60'
    }

    return (
      <TruncatedCell
        className={widthClassName}
        tabIndex={0}
        tooltipContent={tooltipContent}
        tooltipClassName='break-all'
      >
        {limitEnabled ? (
          <span
            className={cn(
              'inline-flex max-w-full min-w-0 items-center gap-1.5',
              isMobile && 'w-full justify-between'
            )}
          >
            <GroupBadge
              group={group}
              ratio={ratio}
              ratioLabel={group ? undefined : t('Inherited')}
              type='text'
              className='px-0'
              containerClassName='gap-2'
            />
            <GroupMultiplierBadge
              label={`≤${maxRatio}x`}
              className={
                isExceeded
                  ? 'border-warning/30 bg-warning/10 text-warning shrink-0 tabular-nums'
                  : 'border-info/30 bg-info/10 text-info shrink-0 tabular-nums'
              }
            />
          </span>
        ) : (
          <GroupBadge
            group={group}
            ratio={ratio}
            ratioLabel={group ? undefined : t('Inherited')}
            type='text'
            className='px-0'
            containerClassName={cn(
              'gap-3',
              isMobile && 'w-full justify-between'
            )}
          />
        )}
      </TruncatedCell>
    )
  }

  let autoWidthClassName = 'max-w-50'
  if (isMobile) {
    autoWidthClassName = 'w-full justify-between'
  } else if (limitEnabled) {
    autoWidthClassName = 'max-w-60'
  }

  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <BadgeCell
            data-api-key-group-cell='auto'
            tabIndex={0}
            className={cn(
              'ml-0 gap-2 overflow-visible text-xs',
              !limitEnabled && 'gap-3',
              autoWidthClassName
            )}
          />
        }
      >
        <StatusBadge
          label={t('Cross-group')}
          variant='info'
          copyable={false}
          className='px-0'
        />
        <span className='inline-flex shrink-0 items-center gap-1.5'>
          <GroupRatioBadge
            ratio={props.ratio}
            isAuto
            shouldReduceMotion={props.shouldReduceMotion}
          />
          {limitEnabled && (
            <GroupMultiplierBadge
              label={`≤${maxRatio}x`}
              className='border-info/30 bg-info/10 text-info shrink-0 tabular-nums'
            />
          )}
        </span>
      </TooltipTrigger>
      <TooltipContent>
        <span className='text-xs'>
          {limitEnabled
            ? t(
                'Automatically selects available groups up to {{max}}x with circuit breaker mechanism',
                { max: maxRatio }
              )
            : t(
                'Automatically selects the best available group with circuit breaker mechanism'
              )}
        </span>
      </TooltipContent>
    </Tooltip>
  )
}
