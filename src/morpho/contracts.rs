use alloy::sol;

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }

        struct Result {
            bool success;
            bytes returnData;
        }

        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }

    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    #[sol(rpc)]
    interface IMorpho {
        function idToMarketParams(bytes32 id)
            external
            view
            returns (
                address loanToken,
                address collateralToken,
                address oracle,
                address irm,
                uint256 lltv
            );

        function market(bytes32 id)
            external
            view
            returns (
                uint128 totalSupplyAssets,
                uint128 totalSupplyShares,
                uint128 totalBorrowAssets,
                uint128 totalBorrowShares,
                uint128 lastUpdate,
                uint128 fee
            );

        function position(bytes32 id, address user)
            external
            view
            returns (
                uint256 supplyShares,
                uint128 borrowShares,
                uint128 collateral
            );
    }

    #[sol(rpc)]
    interface IOracle {
        function price() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IMorphoFlashLiquidator {
        error OnlyExecutor();
        error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
        error RouterNotAllowed(address router);
        error SwapFailed(bytes reason);

        function executeLiquidation(
            MarketParams calldata marketParams,
            address borrower,
            uint256 seizedAssets,
            uint256 repaidShares,
            address swapRouter,
            bytes calldata swapCalldata,
            uint256 minProfit
        ) external returns (uint256 actualSeized, uint256 actualRepaid, uint256 profit);

        function refillGasFromToken(
            address token,
            uint256 amountIn,
            address swapRouter,
            bytes calldata swapCalldata,
            uint256 minNativeOut
        ) external returns (uint256 nativeSentToExecutor);

        function allowedRouters(address router) external view returns (bool);
        function wrappedNative() external view returns (address);
        function gasTopUpTarget() external view returns (uint256);
    }
}
