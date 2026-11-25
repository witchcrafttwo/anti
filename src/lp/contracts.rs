use alloy::{primitives::U256, sol};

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
    interface IUniswapV3Pool {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );

        function liquidity() external view returns (uint128);
        function feeGrowthGlobal0X128() external view returns (uint256);
        function feeGrowthGlobal1X128() external view returns (uint256);
    }
}

/// Decodes `sqrtPriceX96` (word 0) and signed `tick` (word 1) directly from raw `slot0()` bytes.
pub fn decode_slot0_raw(return_data: &[u8]) -> Option<(U256, i32)> {
    if return_data.len() < 64 {
        return None;
    }
    let sqrt_price_x96 = U256::from_be_slice(&return_data[0..32]);
    let tick_bytes: [u8; 4] = return_data[60..64].try_into().ok()?;
    let tick = i32::from_be_bytes(tick_bytes);
    Some((sqrt_price_x96, tick))
}
