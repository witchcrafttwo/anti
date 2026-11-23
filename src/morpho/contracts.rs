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

    #[sol(rpc)]
    interface IMorpho {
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
}
