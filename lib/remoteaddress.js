const net = require( "net" )

/**
 * A channel's remote address must be an IP address, v4 or v6, as an SDP c=
 * line holding an address gives it. A hostname is refused, not resolved: a
 * DNS lookup does not belong on the media path, so the caller resolves it
 * first. Before RTP-43 a channel given one opened with nowhere to send and
 * said nothing.
 *
 * The Rust addon applies the same rule to openchannel and remote(). This
 * applies it on the server (proxy) side as well, so the caller sees the
 * refusal whatever version its nodes run, and a proxied remote(), which the
 * node never answers, still throws.
 * @param { object } [ remote ] - openchannel's remote, or what remote() is given
 * @returns { void }
 * @throws { Error } when remote.address is there and is not an IP address
 */
function checkremoteaddress( remote ) {
  if( !remote || "object" !== typeof remote ) return
  const address = remote.address
  if( undefined === address || null === address ) return

  /* net.isIP takes an IPv6 zone ("fe80::1%eth0"); Rust's IpAddr does not */
  if( "string" === typeof address && 0 !== net.isIP( address ) && !address.includes( "%" ) ) return

  const reason = ( "string" === typeof address )?
    `remote address ${JSON.stringify( address )} is not an IP address: a hostname must be resolved before it is given to projectrtp`:
    "remote address is not a string: it must be an IP address"

  console.error( "projectrtp: " + reason )
  throw Object.assign( new Error( reason ), { "code": "InvalidArg" } )
}

module.exports = { checkremoteaddress }
