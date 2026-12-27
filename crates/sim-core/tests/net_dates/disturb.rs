//! Each case changes one input. Days start at zero.
// (quantity, MRP release, MRP receipt) for steel, with a two-day lead.
// Two units in stock and five due on day ten leave three to buy.
const BASE: &[(u32,u32,u32)] = &[(3,8,10)];
// d. Losing one leaves only one in stock. Five less one is four.
const LOST: &[(u32,u32,u32)] = &[(4,8,10)];
// e. One extra leaves three in stock. Five less three is two.
const SPARE: &[(u32,u32,u32)] = &[(2,8,10)];
// f. A sale for four on day six takes both stock units and two new
// units. All five units on day ten now need a purchase.
const MIDDLE: &[(u32,u32,u32)] = &[(2,4,6),(5,8,10)];
// g. Cancel the only steel sale. The stock stays.
const CANCELED: &[(u32,u32,u32)] = &[];
// h. An open purchase of three covers day ten before the change.
// A new sale of four on day six takes two stock units. A new lot
// beats the open purchase. Two more are missing on day ten.
const EARLIER: &[(u32,u32,u32)] = &[(2,4,6),(2,8,10)];
// One independent purchase of wire with a one-day lead.
const WIRE: &[(u32,u32,u32)] = &[(1,11,12)];
