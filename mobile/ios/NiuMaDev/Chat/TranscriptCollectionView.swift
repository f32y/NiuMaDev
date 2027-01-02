import SwiftUI
import UIKit

import NiuMaDevCore

private enum TranscriptListItem {
    case loadOlderHeader(isLoading: Bool)
    case row(MobileGroupedRow, isFirstRow: Bool)
    case pending(PendingOutgoingMessage, isFirstRow: Bool)

    var id: String {
        switch self {
        case .loadOlderHeader:
            "__transcript_load_older__"
        case .row(let row, _):
            row.primaryItemId
        case .pending(let pending, _):
            pending.id
        }
    }

    func contentDiffers(from other: TranscriptListItem) -> Bool {
        switch (self, other) {
        case (.loadOlderHeader(let lhs), .loadOlderHeader(let rhs)):
            return lhs != rhs
        case (.row(let lRow, let lFirst), .row(let rRow, let rFirst)):
            return lFirst != rFirst || lRow != rRow
        case (.pending(let lMsg, let lFirst), .pending(let rMsg, let rFirst)):
            return lFirst != rFirst
                || lMsg.delivery != rMsg.delivery
                || lMsg.text != rMsg.text
                || lMsg.attachments.map(\.blobId) != rMsg.attachments.map(\.blobId)
        default:
            return true
        }
    }
}

/// `UICollectionView` subclass that notifies the coordinator synchronously whenever
/// self-sizing cells, bounds changes (e.g. keyboard), or content insets alter geometry.
final class TranscriptHostCollectionView: UICollectionView {
    var onLayoutMetricsChanged: (() -> Void)?

    private var lastContentSize: CGSize = .zero
    private var lastBoundsSize: CGSize = .zero
    private var lastAdjustedInset: UIEdgeInsets = .zero

    override func layoutSubviews() {
        super.layoutSubviews()

        let contentChanged = abs(contentSize.height - lastContentSize.height) > 0.5
            || abs(contentSize.width - lastContentSize.width) > 0.5
        let boundsChanged = abs(bounds.size.height - lastBoundsSize.height) > 0.5
            || abs(bounds.size.width - lastBoundsSize.width) > 0.5
        let insetChanged = adjustedContentInset != lastAdjustedInset

        if contentChanged || boundsChanged || insetChanged {
            lastContentSize = contentSize
            lastBoundsSize = bounds.size
            lastAdjustedInset = adjustedContentInset
            onLayoutMetricsChanged?()
        }
    }
}

/// UIKit-backed chat transcript list using `UICollectionViewCompositionalLayout`,
/// `UICollectionViewDiffableDataSource`, and `UIHostingConfiguration`.
///
/// Replaces SwiftUI `ScrollView + LazyVStack + defaultScrollAnchor(.bottom)` to eliminate
/// viewport culling blank screens and ensure deterministic bottom-pinning during streaming,
/// keyboard transitions, and dynamic bottom overlay height changes.
struct TranscriptCollectionView: UIViewRepresentable {
    let rows: [MobileGroupedRow]
    let pendingMessages: [PendingOutgoingMessage]
    let hasOlder: Bool
    let isLoadingOlder: Bool
    let hostId: String
    let core: MobileCore?
    let monospaced: Bool
    let fontSize: CGFloat
    let expansionState: TranscriptExpansionState
    let callbacks: TranscriptCallbacks

    let topOverlayHeight: CGFloat
    let bottomOverlayHeight: CGFloat

    let scrollToBottomToken: Int
    let scrollToBottomAnimated: Bool
    let scrollTargetId: String?

    let onPinnedToBottomChanged: (Bool) -> Void
    let onLoadOlder: () -> Void
    let onConsumedScrollTarget: () -> Void
    let onRetryPending: (String) -> Void
    let onEditPending: (PendingOutgoingMessage) -> Void
    let onDeletePending: (String) -> Void
    let onOpenExternalURL: @MainActor (URL) -> Void

    @Environment(\.locale) private var locale

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self, locale: locale)
    }

    func makeUIView(context: Context) -> TranscriptHostCollectionView {
        let layout = Self.makeLayout()
        let collectionView = TranscriptHostCollectionView(frame: .zero, collectionViewLayout: layout)
        collectionView.backgroundColor = .clear
        collectionView.alwaysBounceVertical = true
        collectionView.keyboardDismissMode = .interactive
        collectionView.contentInsetAdjustmentBehavior = .always
        collectionView.selfSizingInvalidation = .enabledIncludingConstraints
        collectionView.showsHorizontalScrollIndicator = false
        collectionView.delegate = context.coordinator

        context.coordinator.attach(to: collectionView)
        context.coordinator.update(parent: self, locale: locale)

        return collectionView
    }

    func updateUIView(_ uiView: TranscriptHostCollectionView, context: Context) {
        context.coordinator.update(parent: self, locale: locale)
    }

    private static func makeLayout() -> UICollectionViewCompositionalLayout {
        let itemSize = NSCollectionLayoutSize(
            widthDimension: .fractionalWidth(1.0),
            heightDimension: .estimated(80)
        )
        let item = NSCollectionLayoutItem(layoutSize: itemSize)

        let groupSize = NSCollectionLayoutSize(
            widthDimension: .fractionalWidth(1.0),
            heightDimension: .estimated(80)
        )
        let group = NSCollectionLayoutGroup.vertical(layoutSize: groupSize, subitems: [item])
        let section = NSCollectionLayoutSection(group: group)
        section.interGroupSpacing = 14
        section.contentInsets = NSDirectionalEdgeInsets(top: 16, leading: 20, bottom: 20, trailing: 20)

        return UICollectionViewCompositionalLayout(section: section)
    }

    @MainActor
    final class Coordinator: NSObject, UICollectionViewDelegate {
        private var parent: TranscriptCollectionView
        private var locale: Locale

        private weak var collectionView: TranscriptHostCollectionView?
        private var dataSource: UICollectionViewDiffableDataSource<Int, String>?

        private var itemsById: [String: TranscriptListItem] = [:]
        private var orderedIds: [String] = []
        private var orderedRowIds: [String] = []
        private var lastPendingTailId: String?

        private var lastFontSize: CGFloat = 0
        private var lastMonospaced: Bool = false
        private var lastLocaleIdentifier: String = ""
        private var lastTopOverlayHeight: CGFloat = -1
        private var lastBottomOverlayHeight: CGFloat = -1
        private var lastScrollToBottomToken: Int = 0
        private var lastHandledScrollTargetId: String?

        private var isPinnedToBottom: Bool = true
        private var hasUserScrolledUp: Bool = false
        private var isAdjustingContentOffset: Bool = false
        private var isPrependingOlder: Bool = false
        private var didTriggerLoadOlderAtTop: Bool = false
        private var hasAppliedInitialData: Bool = false

        init(parent: TranscriptCollectionView, locale: Locale) {
            self.parent = parent
            self.locale = locale
            self.lastScrollToBottomToken = parent.scrollToBottomToken
            self.lastPendingTailId = parent.pendingMessages.last?.id
        }

        func attach(to collectionView: TranscriptHostCollectionView) {
            self.collectionView = collectionView

            let registration = UICollectionView.CellRegistration<UICollectionViewCell, String> {
                [weak self] cell, _, itemId in
                guard let self, let item = self.itemsById[itemId] else { return }
                cell.backgroundConfiguration = .clear()
                cell.contentConfiguration = self.makeContentConfiguration(for: item)
            }

            dataSource = UICollectionViewDiffableDataSource<Int, String>(
                collectionView: collectionView
            ) { collectionView, indexPath, itemId in
                collectionView.dequeueConfiguredReusableCell(
                    using: registration,
                    for: indexPath,
                    item: itemId
                )
            }

            collectionView.onLayoutMetricsChanged = { [weak self] in
                self?.handleLayoutMetricsChanged()
            }
        }

        func update(parent: TranscriptCollectionView, locale: Locale) {
            let previousItemsById = itemsById
            let previousRowIds = orderedRowIds
            let previousPendingTailId = lastPendingTailId
            let displayChanged = lastFontSize != parent.fontSize
                || lastMonospaced != parent.monospaced
                || lastLocaleIdentifier != locale.identifier

            self.parent = parent
            self.locale = locale
            self.lastFontSize = parent.fontSize
            self.lastMonospaced = parent.monospaced
            self.lastLocaleIdentifier = locale.identifier

            updateInsetsIfNeeded()

            applySnapshotIfNeeded(
                previousItemsById: previousItemsById,
                previousRowIds: previousRowIds,
                displayChanged: displayChanged
            )

            let currentPendingTailId = parent.pendingMessages.last?.id
            lastPendingTailId = currentPendingTailId

            if let currentPendingTailId, currentPendingTailId != previousPendingTailId {
                setPinnedToBottom(true)
                hasUserScrolledUp = false
                snapToBottomIfNeeded(animated: true)
            }

            if parent.scrollToBottomToken != lastScrollToBottomToken {
                lastScrollToBottomToken = parent.scrollToBottomToken
                setPinnedToBottom(true)
                hasUserScrolledUp = false
                snapToBottomIfNeeded(animated: parent.scrollToBottomAnimated)
            }

            if let targetId = parent.scrollTargetId, targetId != lastHandledScrollTargetId {
                lastHandledScrollTargetId = targetId
                scrollToTarget(itemId: targetId)
            } else if parent.scrollTargetId == nil {
                lastHandledScrollTargetId = nil
            }

            if !parent.isLoadingOlder {
                didTriggerLoadOlderAtTop = false
            }
        }

        private func makeContentConfiguration(for item: TranscriptListItem) -> UIHostingConfiguration<AnyView, EmptyView> {
            let hostId = parent.hostId
            let core = parent.core
            let monospaced = parent.monospaced
            let fontSize = parent.fontSize
            let callbacks = parent.callbacks
            let expansionState = parent.expansionState
            let onOpenExternalURL = parent.onOpenExternalURL
            let locale = self.locale

            let content: AnyView

            switch item {
            case .loadOlderHeader(let isLoading):
                let onLoadOlder = parent.onLoadOlder

                content = AnyView(
                    Button {
                        onLoadOlder()
                    } label: {
                        HStack(spacing: 6) {
                            if isLoading {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Image(systemName: "clock.arrow.circlepath")
                            }

                            Text(tr("Load earlier messages"))
                        }
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.accent)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .glassCapsule(interactive: true)
                    }
                    .buttonStyle(.plain)
                    .frame(maxWidth: .infinity)
                    .disabled(isLoading)
                )
            case .row(let row, let isFirstRow):
                content = AnyView(
                    TranscriptRowView(
                        row: row,
                        hostId: hostId,
                        core: core,
                        monospaced: monospaced,
                        fontSize: fontSize,
                        isFirstRow: isFirstRow,
                        callbacks: callbacks
                    )
                    .frame(maxWidth: 760, alignment: .leading)
                    .frame(maxWidth: .infinity)
                )
            case .pending(let pending, let isFirstRow):
                let onRetry = parent.onRetryPending
                let onEdit = parent.onEditPending
                let onDelete = parent.onDeletePending

                content = AnyView(
                    PendingUserMessageRow(
                        message: pending,
                        hostId: hostId,
                        core: core,
                        fontSize: fontSize,
                        isFirstRow: isFirstRow,
                        onOpenImage: callbacks.onOpenImage,
                        onRetry: { onRetry(pending.id) },
                        onEdit: { onEdit(pending) },
                        onDelete: { onDelete(pending.id) }
                    )
                    .frame(maxWidth: 760, alignment: .leading)
                    .frame(maxWidth: .infinity)
                )
            }

            return UIHostingConfiguration {
                AnyView(
                    content
                        .id(item.id)
                        .environment(\.onOpenExternalURL, onOpenExternalURL)
                        .environment(\.transcriptExpansionState, expansionState)
                        .environment(\.locale, locale)
                        .tint(Theme.accent)
                )
            }
            .margins(.all, 0)
        }

        private func updateInsetsIfNeeded() {
            guard let collectionView else { return }
            let top = max(0, parent.topOverlayHeight)
            let bottom = max(0, parent.bottomOverlayHeight)

            guard abs(top - lastTopOverlayHeight) > 0.5
                || abs(bottom - lastBottomOverlayHeight) > 0.5
            else {
                return
            }

            lastTopOverlayHeight = top
            lastBottomOverlayHeight = bottom

            let newInset = UIEdgeInsets(top: top, left: 0, bottom: bottom, right: 0)
            isAdjustingContentOffset = true
            collectionView.contentInset = newInset
            collectionView.verticalScrollIndicatorInsets = newInset
            isAdjustingContentOffset = false

            if isPinnedToBottom && !isUserInteracting(collectionView) {
                snapToBottomIfNeeded(animated: false)
            }
        }

        private func applySnapshotIfNeeded(
            previousItemsById: [String: TranscriptListItem],
            previousRowIds: [String],
            displayChanged: Bool
        ) {
            guard let collectionView, let dataSource else { return }

            var newItems: [TranscriptListItem] = []
            var newIds: [String] = []
            var newRowIds: [String] = []
            var seenIds = Set<String>()

            if parent.hasOlder && !parent.rows.isEmpty {
                let header = TranscriptListItem.loadOlderHeader(isLoading: parent.isLoadingOlder)
                newItems.append(header)
                newIds.append(header.id)
                seenIds.insert(header.id)
            }

            let firstRowId = parent.rows.first?.primaryItemId

            for row in parent.rows {
                let id = row.primaryItemId
                guard seenIds.insert(id).inserted else { continue }
                let item = TranscriptListItem.row(row, isFirstRow: id == firstRowId)
                newItems.append(item)
                newIds.append(id)
                newRowIds.append(id)
            }

            let firstPendingId = parent.pendingMessages.first?.id

            for pending in parent.pendingMessages {
                let id = pending.id
                guard seenIds.insert(id).inserted else { continue }
                let isFirst = parent.rows.isEmpty && id == firstPendingId
                let item = TranscriptListItem.pending(pending, isFirstRow: isFirst)
                newItems.append(item)
                newIds.append(id)
            }

            var newItemsById: [String: TranscriptListItem] = [:]
            newItemsById.reserveCapacity(newItems.count)

            for item in newItems {
                newItemsById[item.id] = item
            }

            var changedIds: [String] = []

            for item in newItems {
                guard let oldItem = previousItemsById[item.id] else { continue }
                if displayChanged || item.contentDiffers(from: oldItem) {
                    changedIds.append(item.id)
                }
            }

            let structureChanged = newIds != orderedIds

            guard structureChanged || !changedIds.isEmpty || !hasAppliedInitialData else {
                return
            }

            let isPrepend = detectPrepend(previousRowIds: previousRowIds, newRowIds: newRowIds)
                && !isPinnedToBottom
                && hasAppliedInitialData

            itemsById = newItemsById
            orderedIds = newIds
            orderedRowIds = newRowIds

            var snapshot = NSDiffableDataSourceSnapshot<Int, String>()
            snapshot.appendSections([0])
            snapshot.appendItems(newIds, toSection: 0)

            if !changedIds.isEmpty {
                snapshot.reconfigureItems(changedIds)
            }

            if isPrepend, let anchorId = previousRowIds.first {
                applyPrependPreservingPosition(
                    snapshot: snapshot,
                    anchorId: anchorId,
                    collectionView: collectionView,
                    dataSource: dataSource
                )
            } else {
                UIView.performWithoutAnimation {
                    dataSource.apply(snapshot, animatingDifferences: false)

                    if !newIds.isEmpty {
                        hasAppliedInitialData = true
                    }

                    if isPinnedToBottom && !isUserInteracting(collectionView) && !newIds.isEmpty {
                        collectionView.layoutIfNeeded()
                        snapToBottomIfNeeded(animated: false)
                    }
                }
            }
        }

        private func detectPrepend(previousRowIds: [String], newRowIds: [String]) -> Bool {
            guard let oldFirst = previousRowIds.first,
                  let newIndex = newRowIds.firstIndex(of: oldFirst),
                  newIndex > 0,
                  newRowIds.count > previousRowIds.count
            else {
                return false
            }

            return newRowIds[newIndex] == oldFirst
        }

        private func applyPrependPreservingPosition(
            snapshot: NSDiffableDataSourceSnapshot<Int, String>,
            anchorId: String,
            collectionView: TranscriptHostCollectionView,
            dataSource: UICollectionViewDiffableDataSource<Int, String>
        ) {
            isPrependingOlder = true
            defer { isPrependingOlder = false }

            let oldAnchorY = dataSource.indexPath(for: anchorId)
                .flatMap { collectionView.layoutAttributesForItem(at: $0)?.frame.origin.y }
            let oldContentHeight = collectionView.contentSize.height
            let oldOffsetY = collectionView.contentOffset.y
            let minOffsetY = -collectionView.adjustedContentInset.top

            UIView.performWithoutAnimation {
                dataSource.apply(snapshot, animatingDifferences: false)
                collectionView.layoutIfNeeded()

                let delta: CGFloat

                if let oldAnchorY,
                   let newAnchorY = dataSource.indexPath(for: anchorId)
                    .flatMap({ collectionView.layoutAttributesForItem(at: $0)?.frame.origin.y }) {
                    delta = newAnchorY - oldAnchorY
                } else {
                    delta = collectionView.contentSize.height - oldContentHeight
                }

                if delta > 0 {
                    isAdjustingContentOffset = true
                    collectionView.contentOffset.y = max(minOffsetY, oldOffsetY + delta)
                    isAdjustingContentOffset = false
                }
            }
        }

        private func handleLayoutMetricsChanged() {
            guard let collectionView else { return }
            guard !isAdjustingContentOffset,
                  !isPrependingOlder,
                  !orderedIds.isEmpty,
                  isPinnedToBottom,
                  !isUserInteracting(collectionView)
            else {
                return
            }

            snapToBottomIfNeeded(animated: false)
        }

        private func snapToBottomIfNeeded(animated: Bool) {
            guard let collectionView,
                  !orderedIds.isEmpty,
                  collectionView.bounds.height > 0
            else {
                return
            }

            let targetY = maxContentOffsetY(for: collectionView)
            guard abs(collectionView.contentOffset.y - targetY) > 0.5 else { return }

            isAdjustingContentOffset = true
            collectionView.setContentOffset(
                CGPoint(x: collectionView.contentOffset.x, y: targetY),
                animated: animated
            )
            isAdjustingContentOffset = false
        }

        private func scrollToTarget(itemId: String) {
            guard let collectionView, let dataSource else { return }

            if let indexPath = dataSource.indexPath(for: itemId) {
                setPinnedToBottom(false)
                hasUserScrolledUp = true
                collectionView.scrollToItem(at: indexPath, at: .centeredVertically, animated: true)
            }

            DispatchQueue.main.async { [weak self] in
                self?.parent.onConsumedScrollTarget()
            }
        }

        private func maxContentOffsetY(for collectionView: UICollectionView) -> CGFloat {
            let inset = collectionView.adjustedContentInset
            return max(
                -inset.top,
                collectionView.contentSize.height + inset.bottom - collectionView.bounds.height
            )
        }

        private func isUserInteracting(_ scrollView: UIScrollView) -> Bool {
            scrollView.isDragging || scrollView.isTracking || scrollView.isDecelerating
        }

        private func setPinnedToBottom(_ pinned: Bool) {
            guard isPinnedToBottom != pinned else { return }
            isPinnedToBottom = pinned
            let callback = parent.onPinnedToBottomChanged

            DispatchQueue.main.async {
                callback(pinned)
            }
        }

        // MARK: - UIScrollViewDelegate

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            guard let collectionView,
                  !isAdjustingContentOffset,
                  !isPrependingOlder,
                  !orderedIds.isEmpty,
                  collectionView.bounds.height > 0
            else {
                return
            }

            let minY = -collectionView.adjustedContentInset.top
            let maxY = maxContentOffsetY(for: collectionView)
            let scrollable = maxY > minY + 24
            let distanceFromBottom = maxY - collectionView.contentOffset.y
            let distanceFromTop = collectionView.contentOffset.y - minY

            if !scrollable || distanceFromBottom <= 28 {
                setPinnedToBottom(true)
            } else if isUserInteracting(scrollView) && distanceFromBottom > 48 {
                setPinnedToBottom(false)
                hasUserScrolledUp = true
            }

            if parent.hasOlder
                && !parent.isLoadingOlder
                && hasUserScrolledUp
                && scrollable
                && distanceFromBottom > 120 {
                if distanceFromTop <= 140 && !didTriggerLoadOlderAtTop {
                    didTriggerLoadOlderAtTop = true
                    let loadOlder = parent.onLoadOlder

                    DispatchQueue.main.async {
                        loadOlder()
                    }
                } else if distanceFromTop > 220 {
                    didTriggerLoadOlderAtTop = false
                }
            }
        }

        func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
            reconcilePinAfterInteraction(scrollView)
        }

        func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
            if !decelerate {
                reconcilePinAfterInteraction(scrollView)
            }
        }

        private func reconcilePinAfterInteraction(_ scrollView: UIScrollView) {
            guard let collectionView, !orderedIds.isEmpty else { return }
            let minY = -collectionView.adjustedContentInset.top
            let maxY = maxContentOffsetY(for: collectionView)
            let scrollable = maxY > minY + 24
            let distanceFromBottom = maxY - collectionView.contentOffset.y

            if !scrollable || distanceFromBottom <= 28 {
                setPinnedToBottom(true)
            }
        }
    }
}
