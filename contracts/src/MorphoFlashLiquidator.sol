// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

/// @notice Minimal Morpho Blue structs and interface for native 0%-fee flash-callback liquidations.
struct MarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IMorpho {
    function liquidate(
        MarketParams memory marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes memory data
    ) external returns (uint256, uint256);
}

interface IERC20Minimal {
    function balanceOf(address account) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IWrappedNative {
    function withdraw(uint256 wad) external;
}

/// @title MorphoFlashLiquidator
/// @notice Zero-principal atomic flash-callback liquidator for Morpho Blue with automatic executor gas self-refill.
///         1. Calls `IMorpho.liquidate(...)` which sends seized collateral first (0% flashloan fee).
///         2. Inside `onMorphoLiquidate`, swaps seized collateral -> loanToken via an allowlisted DEX router.
///         3. Approves exact `repaidAssets` back to Morpho Blue.
///         4. Enforces atomic on-chain `minProfit` in `loanToken` (reverts entire tx if unprofitable).
///         5. Auto-refills executor's native gas up to `gasTopUpTarget` (instantly for wrappedNative profits,
///            or via `gasReserveBps` + `refillGasFromToken` for stablecoin profits) and sweeps all surplus to `profitRecipient`.
contract MorphoFlashLiquidator {
    error OnlyOwner();
    error OnlyExecutor();
    error OnlyMorpho();
    error NotInLiquidation();
    error Reentrancy();
    error ZeroAddress();
    error InvalidLiquidationAmounts();
    error InvalidBps();
    error WrappedNativeNotSet();
    error RouterNotAllowed(address router);
    error SwapFailed(bytes reason);
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error InsufficientNativeOut(uint256 actualOut, uint256 minOut);
    error SafeTransferFailed(address token);
    error SafeApproveFailed(address token);
    error NativeTransferFailed();

    event ExecutorUpdated(address indexed oldExecutor, address indexed newExecutor);
    event ProfitRecipientUpdated(address indexed oldRecipient, address indexed newRecipient);
    event GasConfigUpdated(address indexed wrappedNative, uint256 gasTopUpTarget, uint16 gasReserveBps);
    event RouterAllowedUpdated(address indexed router, bool allowed);
    event OwnershipTransferred(address indexed oldOwner, address indexed newOwner);
    event GasAutoToppedUp(address indexed executor, uint256 nativeAmount);
    event LiquidationExecuted(
        address indexed borrower,
        address indexed collateralToken,
        address indexed loanToken,
        uint256 seizedAssets,
        uint256 repaidAssets,
        uint256 profit,
        address swapRouter
    );

    struct CallbackData {
        address loanToken;
        address collateralToken;
        address swapRouter;
        bytes swapCalldata;
    }

    address public immutable morpho;
    address public owner;
    address public executor;
    address public profitRecipient;
    address public wrappedNative;
    uint256 public gasTopUpTarget;
    uint16 public gasReserveBps; // e.g., 3000 = retain 30% of non-native profits while executor is below gasTopUpTarget
    mapping(address => bool) public allowedRouters;

    // 1 = idle, 2 = active liquidation callback
    uint256 private _lock = 1;

    modifier onlyOwner() {
        if (msg.sender != owner) revert OnlyOwner();
        _;
    }

    modifier onlyExecutorOrOwner() {
        if (msg.sender != executor && msg.sender != owner) revert OnlyExecutor();
        _;
    }

    constructor(
        address _morpho,
        address _executor,
        address _profitRecipient,
        address _wrappedNative,
        uint256 _gasTopUpTarget,
        uint16 _gasReserveBps,
        address[] memory _initialRouters
    ) {
        if (_morpho == address(0) || _executor == address(0) || _profitRecipient == address(0)) {
            revert ZeroAddress();
        }
        if (_gasReserveBps > 10_000) revert InvalidBps();

        morpho = _morpho;
        owner = msg.sender;
        executor = _executor;
        profitRecipient = _profitRecipient;
        wrappedNative = _wrappedNative;
        gasTopUpTarget = _gasTopUpTarget;
        gasReserveBps = _gasReserveBps;

        emit GasConfigUpdated(_wrappedNative, _gasTopUpTarget, _gasReserveBps);

        for (uint256 i = 0; i < _initialRouters.length; ++i) {
            address r = _initialRouters[i];
            if (r != address(0)) {
                allowedRouters[r] = true;
                emit RouterAllowedUpdated(r, true);
            }
        }
    }

    receive() external payable {}

    /// @notice Executes an atomic flash-callback liquidation on Morpho Blue.
    /// @dev Reverts atomically if realized net profit in `loanToken` is below `minProfit`.
    function executeLiquidation(
        MarketParams calldata marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapRouter,
        bytes calldata swapCalldata,
        uint256 minProfit
    )
        external
        onlyExecutorOrOwner
        returns (uint256 actualSeized, uint256 actualRepaid, uint256 profit)
    {
        if (_lock != 1) revert Reentrancy();
        if (borrower == address(0)) revert ZeroAddress();
        if ((seizedAssets == 0) == (repaidShares == 0)) revert InvalidLiquidationAmounts();
        if (marketParams.collateralToken != marketParams.loanToken) {
            if (!allowedRouters[swapRouter]) revert RouterNotAllowed(swapRouter);
        }

        _lock = 2;

        uint256 loanBefore = IERC20Minimal(marketParams.loanToken).balanceOf(address(this));
        uint256 collBefore = IERC20Minimal(marketParams.collateralToken).balanceOf(address(this));

        bytes memory cbData = abi.encode(
            CallbackData({
                loanToken: marketParams.loanToken,
                collateralToken: marketParams.collateralToken,
                swapRouter: swapRouter,
                swapCalldata: swapCalldata
            })
        );

        (actualSeized, actualRepaid) = IMorpho(morpho).liquidate(
            marketParams,
            borrower,
            seizedAssets,
            repaidShares,
            cbData
        );

        uint256 loanAfter = IERC20Minimal(marketParams.loanToken).balanceOf(address(this));
        profit = loanAfter > loanBefore ? loanAfter - loanBefore : 0;
        if (profit < minProfit) {
            revert InsufficientProfit(profit, minProfit);
        }

        // Distribute profit: auto-refill executor native gas up to gasTopUpTarget, sweep surplus to profitRecipient
        if (profit > 0) {
            _distributeProfit(marketParams.loanToken, profit);
        }

        // Sweep any leftover collateral dust if swap did not consume 100%
        if (marketParams.collateralToken != marketParams.loanToken) {
            uint256 collAfter = IERC20Minimal(marketParams.collateralToken).balanceOf(address(this));
            if (collAfter > collBefore) {
                _safeTransfer(marketParams.collateralToken, profitRecipient, collAfter - collBefore);
            }
        }

        _lock = 1;

        emit LiquidationExecuted(
            borrower,
            marketParams.collateralToken,
            marketParams.loanToken,
            actualSeized,
            actualRepaid,
            profit,
            swapRouter
        );
    }

    /// @notice Converts retained ERC20 profit tokens inside this contract into native gas for `executor`.
    /// @dev Any surplus above `gasTopUpTarget` is forwarded to `profitRecipient`.
    function refillGasFromToken(
        address token,
        uint256 amountIn,
        address swapRouter,
        bytes calldata swapCalldata,
        uint256 minNativeOut
    ) external onlyExecutorOrOwner returns (uint256 nativeSentToExecutor) {
        if (_lock != 1) revert Reentrancy();
        if (wrappedNative == address(0)) revert WrappedNativeNotSet();
        if (token == address(0) || amountIn == 0) revert InvalidLiquidationAmounts();

        _lock = 2;

        uint256 nativeOut;
        if (token == wrappedNative) {
            nativeOut = _unwrapNative(amountIn);
        } else {
            if (!allowedRouters[swapRouter]) revert RouterNotAllowed(swapRouter);
            uint256 wnBefore = IERC20Minimal(wrappedNative).balanceOf(address(this));
            _safeApprove(token, swapRouter, amountIn);
            (bool ok, bytes memory ret) = swapRouter.call(swapCalldata);
            if (!ok) revert SwapFailed(ret);
            _safeApprove(token, swapRouter, 0);

            uint256 wnAfter = IERC20Minimal(wrappedNative).balanceOf(address(this));
            uint256 wnGained = wnAfter > wnBefore ? wnAfter - wnBefore : 0;
            nativeOut = wnGained > 0 ? _unwrapNative(wnGained) : 0;
        }

        if (nativeOut < minNativeOut) {
            revert InsufficientNativeOut(nativeOut, minNativeOut);
        }

        uint256 execBal = executor.balance;
        uint256 need = gasTopUpTarget > execBal ? gasTopUpTarget - execBal : 0;
        nativeSentToExecutor = nativeOut < need ? nativeOut : need;

        if (nativeSentToExecutor > 0) {
            _safeSendNative(executor, nativeSentToExecutor);
            emit GasAutoToppedUp(executor, nativeSentToExecutor);
        }
        uint256 surplus = nativeOut - nativeSentToExecutor;
        if (surplus > 0) {
            _safeSendNative(profitRecipient, surplus);
        }

        _lock = 1;
    }

    /// @notice Morpho Blue flash-liquidation callback. Invoked strictly by `morpho` during `executeLiquidation`.
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != morpho) revert OnlyMorpho();
        if (_lock != 2) revert NotInLiquidation();

        CallbackData memory cb = abi.decode(data, (CallbackData));

        if (cb.collateralToken != cb.loanToken) {
            uint256 collBal = IERC20Minimal(cb.collateralToken).balanceOf(address(this));
            if (collBal > 0) {
                _safeApprove(cb.collateralToken, cb.swapRouter, collBal);
                (bool ok, bytes memory ret) = cb.swapRouter.call(cb.swapCalldata);
                if (!ok) revert SwapFailed(ret);
                _safeApprove(cb.collateralToken, cb.swapRouter, 0);
            }
        }

        // Approve Morpho Blue to pull exact repayment at the end of liquidate()
        _safeApprove(cb.loanToken, morpho, repaidAssets);
    }

    // =========================================================================
    // Internal profit & gas-refill helpers
    // =========================================================================

    function _distributeProfit(address loanToken, uint256 profit) internal {
        uint256 execBal = executor.balance;
        if (gasTopUpTarget > execBal) {
            uint256 need = gasTopUpTarget - execBal;

            // Case 1: Profit is already in wrapped native token (WETH/WHYPE/WMON/WPOL) -> instant 1-tx unwrap!
            if (wrappedNative != address(0) && loanToken == wrappedNative) {
                uint256 topUp = profit < need ? profit : need;
                uint256 unwrapped = _tryUnwrapNative(topUp);
                if (unwrapped > 0) {
                    _safeSendNative(executor, unwrapped);
                    emit GasAutoToppedUp(executor, unwrapped);
                    uint256 remaining = profit - unwrapped;
                    if (remaining > 0) {
                        _safeTransfer(loanToken, profitRecipient, remaining);
                    }
                    return;
                }
            }

            // Case 2: Non-native profit (e.g. USDC/USDT) while low on gas -> keep gasReserveBps in contract
            // so the bot can call refillGasFromToken() to replenish native gas, and send the rest to profitRecipient.
            if (gasReserveBps > 0 && wrappedNative != address(0)) {
                uint256 reserve = (profit * gasReserveBps) / 10_000;
                uint256 toRecipient = profit - reserve;
                if (toRecipient > 0) {
                    _safeTransfer(loanToken, profitRecipient, toRecipient);
                }
                return;
            }
        }

        // Executor already has enough gas (or gas top-up disabled) -> sweep 100% to profitRecipient
        _safeTransfer(loanToken, profitRecipient, profit);
    }

    function _unwrapNative(uint256 amount) internal returns (uint256) {
        uint256 balBefore = address(this).balance;
        IWrappedNative(wrappedNative).withdraw(amount);
        uint256 balAfter = address(this).balance;
        return balAfter > balBefore ? balAfter - balBefore : 0;
    }

    function _tryUnwrapNative(uint256 amount) internal returns (uint256) {
        uint256 balBefore = address(this).balance;
        (bool ok, ) = wrappedNative.call(
            abi.encodeWithSelector(IWrappedNative.withdraw.selector, amount)
        );
        if (!ok) return 0;
        uint256 balAfter = address(this).balance;
        return balAfter > balBefore ? balAfter - balBefore : 0;
    }

    function _safeSendNative(address to, uint256 amount) internal {
        (bool ok, ) = payable(to).call{value: amount}("");
        if (!ok) revert NativeTransferFailed();
    }

    // =========================================================================
    // Owner-only administration & emergency rescue
    // =========================================================================

    function setExecutor(address newExecutor) external onlyOwner {
        if (newExecutor == address(0)) revert ZeroAddress();
        emit ExecutorUpdated(executor, newExecutor);
        executor = newExecutor;
    }

    function setProfitRecipient(address newRecipient) external onlyOwner {
        if (newRecipient == address(0)) revert ZeroAddress();
        emit ProfitRecipientUpdated(profitRecipient, newRecipient);
        profitRecipient = newRecipient;
    }

    function setGasConfig(
        address _wrappedNative,
        uint256 _gasTopUpTarget,
        uint16 _gasReserveBps
    ) external onlyOwner {
        if (_gasReserveBps > 10_000) revert InvalidBps();
        wrappedNative = _wrappedNative;
        gasTopUpTarget = _gasTopUpTarget;
        gasReserveBps = _gasReserveBps;
        emit GasConfigUpdated(_wrappedNative, _gasTopUpTarget, _gasReserveBps);
    }

    function setAllowedRouter(address router, bool allowed) external onlyOwner {
        if (router == address(0)) revert ZeroAddress();
        allowedRouters[router] = allowed;
        emit RouterAllowedUpdated(router, allowed);
    }

    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert ZeroAddress();
        emit OwnershipTransferred(owner, newOwner);
        owner = newOwner;
    }

    function rescueToken(address token) external onlyOwner {
        uint256 bal = IERC20Minimal(token).balanceOf(address(this));
        if (bal > 0) {
            _safeTransfer(token, profitRecipient, bal);
        }
    }

    function rescueETH() external onlyOwner {
        uint256 bal = address(this).balance;
        if (bal > 0) {
            _safeSendNative(profitRecipient, bal);
        }
    }

    // =========================================================================
    // Non-standard ERC20-safe helpers (USDT / void-return compatible)
    // =========================================================================

    function _safeApprove(address token, address spender, uint256 amount) internal {
        if (amount > 0) {
            // Reset to 0 first for USDT-style tokens that revert on non-zero -> non-zero approve
            (bool resetOk, bytes memory resetRet) = token.call(
                abi.encodeWithSelector(IERC20Minimal.approve.selector, spender, 0)
            );
            if (!resetOk || (resetRet.length != 0 && !abi.decode(resetRet, (bool)))) {
                revert SafeApproveFailed(token);
            }
        }
        (bool ok, bytes memory ret) = token.call(
            abi.encodeWithSelector(IERC20Minimal.approve.selector, spender, amount)
        );
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) {
            revert SafeApproveFailed(token);
        }
    }

    function _safeTransfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(
            abi.encodeWithSelector(IERC20Minimal.transfer.selector, to, amount)
        );
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) {
            revert SafeTransferFailed(token);
        }
    }
}
